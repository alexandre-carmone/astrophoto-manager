//! Astrophoto Manager server.
//!
//! Serves both the JSON API and the compiled frontend from one binary, over one
//! router. Point `--library-root` at where the FITS library should live and
//! `--dist-dir` at Trunk's output.

use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Router;
use clap::Parser;
use sqlx::SqlitePool;
use tower_http::services::ServeDir;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

mod api;
mod config;
mod db;
mod error;
mod ingest;
mod library;
mod matcher;
mod resolve;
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
    ] {
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating {}", dir.display()))?;
    }

    let db = Db::open(&config.db_path()).await?;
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
