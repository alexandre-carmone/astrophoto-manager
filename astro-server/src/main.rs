//! Astrophoto Manager server.
//!
//! An archive of calibrated light frames, plus a shared library of master bias
//! and master dark frames. Serves both the JSON API and the compiled frontend
//! from one binary, over one router. Point `--library-root` at where the FITS
//! library should live and `--dist-dir` at Trunk's output.

use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Router;
use clap::Parser;
use sqlx::SqlitePool;
use tower_http::services::ServeDir;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

mod api;
mod catalog;
mod config;
mod db;
mod error;
mod export;
mod identify;
mod ingest;
mod library;
mod masterimport;
mod resolve;
mod solver;
mod suggest;
mod trash;

use config::Config;
use db::Db;
use ingest::IngestHandle;

/// Shared, cheaply clonable application state.
#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub config: Arc<Config>,
    pub ingest: IngestHandle,
}

impl AppState {
    /// Convenience for the many call sites that only need a reader.
    #[allow(dead_code)]
    pub fn read(&self) -> &SqlitePool {
        &self.db.read
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::registry()
        .with(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "astro_server=info,tower_http=warn".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let config = Arc::new(Config::parse());

    // Create the library skeleton up front so a first run does not fail halfway
    // through an import for want of a directory.
    for dir in [
        config.library_root.clone(),
        config.data_dir(),
        config.staging_dir(),
        config.thumbs_dir(),
        config.quarantine_dir(),
        config.solve_dir(),
        config.sessions_dir(),
        config.masters_dir(),
    ] {
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    }

    // Logged as well as returned: under `restart: unless-stopped` the refusal
    // of an old library repeats in the container log, and it has to read as an
    // instruction rather than a backtrace.
    let db = match Db::open(&config.db_path()).await {
        Ok(db) => db,
        Err(e) => {
            tracing::error!("{e:#}");
            return Err(e);
        }
    };

    // Seed before anything can ask the catalogue a question. Free on every
    // start but the first after a catalogue version bump.
    let seeded = catalog::seed(&db)
        .await
        .context("seeding the object catalogue")?;
    if seeded > 0 {
        tracing::info!(objects = seeded, "seeded the deep-sky catalogue");
        // Targets created from an OBJECT card alone have a name and nothing
        // else. Coordinates make them suggestible, and improve panel assignment
        // for every future import.
        match identify::enrich_targets(&db).await {
            Ok(n) if n > 0 => tracing::info!(targets = n, "filled in target coordinates"),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "could not enrich targets from the catalogue"),
        }
    }

    // Say plainly whether solving is on. The alternative is leaving the user to
    // infer it from frames that quietly never get coordinates.
    match (config.solve_enabled, config.solver_available()) {
        (true, true) => {
            tracing::info!(astap = %config.astap_bin.display(), "plate solving enabled")
        }
        (true, false) => tracing::info!(
            astap = %config.astap_bin.display(),
            "plate solving disabled: no solver found — header coordinates are still used"
        ),
        (false, _) => tracing::info!("plate solving disabled by configuration"),
    }

    tracing::info!(
        library = %config.library_root.display(),
        database = %config.db_path().display(),
        "library ready"
    );

    let (ingest_handle, deferred_rx) = ingest::spawn(config.cpu_workers());
    let state = AppState {
        db,
        config: config.clone(),
        ingest: ingest_handle,
    };

    // Finish or discard anything an unclean shutdown left mid-flight, and
    // re-queue thumbnails and statistics that never ran.
    if let Err(e) = ingest::reconcile(&state).await {
        tracing::warn!(error = %e, "reconciliation after restart did not fully complete");
    }

    tokio::spawn(ingest::run_deferred_worker(state.clone(), deferred_rx));

    // A fresh catalogue means every unclassified frame in the library deserves
    // another look. Gated on `seeded` so this happens once, after the data
    // changes, and every ordinary restart is free.
    if seeded > 0 {
        let state = state.clone();
        tokio::spawn(async move {
            match identify::backfill(&state, identify::Scope::All, &[]).await {
                Ok(r) if r.examined > 0 => tracing::info!(
                    examined = r.examined,
                    suggested = r.suggested,
                    "identified fields in the existing library"
                ),
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "backfilling field suggestions failed"),
            }
        });
    }

    // Empty the trash of anything past its retention window, now and every hour
    // after. Hourly is far more often than a 30-day window needs, but it is what
    // makes a *short* retention behave the way someone who shortened it expects.
    {
        let state = state.clone();
        tokio::spawn(async move {
            loop {
                if let Err(e) = trash::purge_expired(&state).await {
                    tracing::warn!(error = %e, "purging expired trash did not complete");
                }
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            }
        });
    }

    let dist = config.dist_dir.clone();
    if !dist.exists() {
        tracing::warn!(
            path = %dist.display(),
            "frontend bundle not found — run `just build-wasm` (the API still works)"
        );
    }

    let app: Router = api::router()
        .fallback_service(ServeDir::new(&dist).append_index_html_on_directories(true))
        .layer(
            // A single frame upload is ~50 MB; the default 2 MB limit would
            // reject every real file. Per-file enforcement happens while
            // streaming, in the upload handler.
            axum::extract::DefaultBodyLimit::max(config.max_upload_bytes() * 4),
        )
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&config.http_addr)
        .await
        .with_context(|| format!("binding {}", config.http_addr))?;
    tracing::info!(addr = %config.http_addr, "listening");

    axum::serve(listener, app).await.context("http server")?;
    Ok(())
}
