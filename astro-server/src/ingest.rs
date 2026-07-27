//! The ingest pipeline: from "there is a file" to "there is a row, a thumbnail
//! and a set of calibration assignments".
//!
//! # Per-file state machine
//!
//! ```text
//! discovered → hashing ─┬→ duplicate
//!                       └→ parsing → resolved → staged → committed
//!                             (any stage → failed / skipped)
//!                       post-commit, deferred: thumbnail + quality stats
//! ```
//!
//! # Ordering, and which failure mode we chose
//!
//! The database row is written **before** the file is materialized, with
//! `materialized = 0` and the final path already recorded. Only then is the file
//! copied into place and the flag flipped.
//!
//! The alternative — move the file first, then commit — leaves orphaned *files*
//! scattered through the tree after a crash, and finding them means re-hashing
//! the entire library. Orphaned *rows* are one indexed query
//! (`WHERE materialized = 0`), which is why [`reconcile`] can clean up in
//! milliseconds at startup. Pick the failure mode you can actually recover from.
//!
//! # Responsiveness
//!
//! Thumbnails and star detection are always deferred. Reading full pixel data
//! dominates the time budget by an order of magnitude, so a 500-frame scan shows
//! rows in the UI within seconds with placeholder tiles, and the images fill in
//! afterwards. This is the single decision that makes a large import feel fast.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use astro_core::fits;
use astro_core::headers::{self, FrameMeta};
use astro_core::model::FrameType;
use astro_core::stats::{self, StatsOptions, ThumbOptions};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use tokio::sync::{Semaphore, broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use crate::AppState;
use crate::library::{self, PathParts};
use crate::resolve;

/// User-supplied facts that take precedence over what the headers say.
///
/// Every field is optional. They exist because three things genuinely cannot be
/// read reliably from a FITS header: `OBJECT` is often a sequence name or blank,
/// `DATE-OBS` is occasionally absent altogether, and whether a set of pointings
/// is a mosaic or just the same target reframed is not decidable from
/// coordinates. When the user already knows, asserting it beats guessing.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImportOverrides {
    /// Forces the target for every *light* in the job. Calibration frames are
    /// unaffected — darks and bias belong to a camera, flats to a train.
    pub target: Option<String>,
    /// Local civil date of the evening, `YYYY-MM-DD`. Forces session assignment,
    /// and supplies an observation date for frames whose header has none.
    pub night_of: Option<String>,
    /// Allow new mosaic panels to be created for pointings that fall outside
    /// every known panel, instead of flagging them for review.
    #[serde(default)]
    pub mosaic: bool,
    /// Forces every light in the job into this mosaic panel. For the common
    /// layout where each panel was captured into its own directory, and for
    /// capture software that does not record the panel in `OBJECT` at all.
    pub panel: Option<i64>,
}

impl ImportOverrides {
    /// Reject a malformed date up front rather than letting it silently fail to
    /// parse deep inside the pipeline for every file in the job.
    pub fn validate(&self) -> Result<()> {
        if let Some(d) = &self.night_of {
            let ok = d.len() == 10
                && d.as_bytes()[4] == b'-'
                && d.as_bytes()[7] == b'-'
                && d.chars().filter(char::is_ascii_digit).count() == 8;
            if !ok {
                anyhow::bail!("date must be in YYYY-MM-DD form, got {d:?}");
            }
        }
        Ok(())
    }

    async fn load(pool: &sqlx::SqlitePool, job_id: i64) -> Self {
        let row = sqlx::query(
            "SELECT override_target, override_night_of, override_mosaic, override_panel
             FROM ingest_jobs WHERE id = ?",
        )
        .bind(job_id)
        .fetch_optional(pool)
        .await;
        match row {
            Ok(Some(r)) => ImportOverrides {
                target: r.get(0),
                night_of: r.get(1),
                mosaic: r.get::<i64, _>(2) == 1,
                panel: r.get(3),
            },
            _ => ImportOverrides::default(),
        }
    }
}

/// A progress snapshot, pushed to the UI over SSE and returned by the polling
/// endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobProgress {
    pub job_id: i64,
    pub state: String,
    pub total: i64,
    pub processed: i64,
    pub imported: i64,
    pub duplicates: i64,
    pub skipped: i64,
    pub failed: i64,
    pub current_path: Option<String>,
    pub error: Option<String>,
}

/// Shared ingest machinery: the progress bus, the CPU permit pool, and the
/// deferred thumbnail/stats queue.
#[derive(Clone)]
pub struct IngestHandle {
    progress: broadcast::Sender<JobProgress>,
    /// Bounds CPU-bound work so axum's request threads always have somewhere to
    /// run. Import throughput is not worth an unresponsive UI.
    cpu: Arc<Semaphore>,
    deferred: mpsc::UnboundedSender<i64>,
    cancels: Arc<std::sync::Mutex<std::collections::HashMap<i64, CancellationToken>>>,
}

impl IngestHandle {
    pub fn subscribe(&self) -> broadcast::Receiver<JobProgress> {
        self.progress.subscribe()
    }

    pub fn cancel(&self, job_id: i64) -> bool {
        let map = self.cancels.lock().unwrap();
        match map.get(&job_id) {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    /// Queue a frame for thumbnail and quality-stat computation.
    pub fn defer(&self, frame_id: i64) {
        let _ = self.deferred.send(frame_id);
    }
}

/// Build the ingest machinery and spawn its background worker.
pub fn spawn(cpu_workers: usize) -> (IngestHandle, mpsc::UnboundedReceiver<i64>) {
    // Capacity 256: SSE subscribers that fall behind get a Lagged error and
    // resync from the polling endpoint, which is strictly better than the
    // producer blocking on a slow browser.
    let (progress, _) = broadcast::channel(256);
    let (deferred, rx) = mpsc::unbounded_channel();
    (
        IngestHandle {
            progress,
            cpu: Arc::new(Semaphore::new(cpu_workers.max(1))),
            deferred,
            cancels: Arc::new(std::sync::Mutex::new(Default::default())),
        },
        rx,
    )
}

/// The background worker that drains the deferred queue.
pub async fn run_deferred_worker(state: AppState, mut rx: mpsc::UnboundedReceiver<i64>) {
    while let Some(frame_id) = rx.recv().await {
        if let Err(e) = process_deferred(&state, frame_id).await {
            tracing::warn!(frame_id, error = %e, "deferred processing failed");
            let _ = sqlx::query(
                "UPDATE frames SET thumb_state = 'failed', stats_state = 'failed' WHERE id = ?",
            )
            .bind(frame_id)
            .execute(&state.db.write)
            .await;
        }
    }
}

// ── Job lifecycle ────────────────────────────────────────────────────────────

/// Create a scan job row and start it in the background.
///
/// Returns immediately with the job id; the caller replies `202 Accepted` and
/// the UI follows along over SSE.
pub async fn start_scan(
    state: AppState,
    root: PathBuf,
    delete_source: bool,
    overrides: ImportOverrides,
) -> Result<i64> {
    overrides.validate()?;
    let row = sqlx::query(
        "INSERT INTO ingest_jobs
            (kind, root_path, delete_source, state,
             override_target, override_night_of, override_mosaic, override_panel)
         VALUES ('scan', ?, ?, 'queued', ?, ?, ?, ?) RETURNING id",
    )
    .bind(root.to_string_lossy().to_string())
    .bind(delete_source as i64)
    .bind(&overrides.target)
    .bind(&overrides.night_of)
    .bind(overrides.mosaic as i64)
    .bind(overrides.panel)
    .fetch_one(&state.db.write)
    .await?;
    let job_id: i64 = row.get(0);

    let token = CancellationToken::new();
    state
        .ingest
        .cancels
        .lock()
        .unwrap()
        .insert(job_id, token.clone());

    tokio::spawn(async move {
        if let Err(e) = run_scan(state.clone(), job_id, root, delete_source, overrides, token).await
        {
            tracing::error!(job_id, error = %e, "scan job failed");
            let _ = sqlx::query(
                "UPDATE ingest_jobs SET state = 'failed', error = ?,
                    finished_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?",
            )
            .bind(e.to_string())
            .bind(job_id)
            .execute(&state.db.write)
            .await;
            let _ = publish(&state, job_id).await;
        }
        state.ingest.cancels.lock().unwrap().remove(&job_id);
    });

    Ok(job_id)
}

/// Create an upload job. Files arrive one at a time via [`ingest_uploaded_file`].
pub async fn start_upload_job(state: &AppState, overrides: ImportOverrides) -> Result<i64> {
    overrides.validate()?;
    let row = sqlx::query(
        "INSERT INTO ingest_jobs
            (kind, delete_source, state, started_at,
             override_target, override_night_of, override_mosaic, override_panel)
         VALUES ('upload', 1, 'running', strftime('%Y-%m-%dT%H:%M:%fZ','now'), ?, ?, ?, ?)
         RETURNING id",
    )
    .bind(&overrides.target)
    .bind(&overrides.night_of)
    .bind(overrides.mosaic as i64)
    .bind(overrides.panel)
    .fetch_one(&state.db.write)
    .await?;
    Ok(row.get(0))
}

/// Ingest a file already streamed into the staging area.
///
/// `delete_source` is 1 for uploads because the staged copy *is* ours — the
/// user's original never left their machine.
pub async fn ingest_uploaded_file(
    state: &AppState,
    job_id: i64,
    staged: &Path,
    original_name: &str,
) -> Result<ItemOutcome> {
    let overrides = ImportOverrides::load(&state.db.read, job_id).await;
    let outcome = process_file(state, job_id, staged, Some(original_name), true, &overrides).await;
    record_outcome(state, job_id, staged, &outcome).await?;
    publish(&state.clone(), job_id).await.ok();
    outcome
}

pub async fn finish_upload_job(state: &AppState, job_id: i64) -> Result<()> {
    sqlx::query(
        "UPDATE ingest_jobs SET state = 'done',
            finished_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?",
    )
    .bind(job_id)
    .execute(&state.db.write)
    .await?;
    publish(state, job_id).await.ok();
    Ok(())
}

async fn run_scan(
    state: AppState,
    job_id: i64,
    root: PathBuf,
    delete_source: bool,
    overrides: ImportOverrides,
    token: CancellationToken,
) -> Result<()> {
    if !root.is_dir() {
        anyhow::bail!("{} is not a directory", root.display());
    }

    sqlx::query(
        "UPDATE ingest_jobs SET state = 'discovering',
            started_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?",
    )
    .bind(job_id)
    .execute(&state.db.write)
    .await?;
    publish(&state, job_id).await.ok();

    // Discovery runs to completion before processing so `total` is a real
    // denominator rather than a bar that jumps around. Walking a directory tree
    // is fast compared with hashing even a handful of frames.
    let library_root = state.config.library_root.clone();
    let discovered = tokio::task::spawn_blocking(move || discover(&root, &library_root)).await??;

    sqlx::query("UPDATE ingest_jobs SET total = ?, state = 'running' WHERE id = ?")
        .bind(discovered.len() as i64)
        .bind(job_id)
        .execute(&state.db.write)
        .await?;
    publish(&state, job_id).await.ok();

    for path in discovered {
        // Cancellation is checked between files, never inside one, so nothing is
        // left half-copied.
        if token.is_cancelled() {
            sqlx::query(
                "UPDATE ingest_jobs SET state = 'cancelled',
                    finished_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?",
            )
            .bind(job_id)
            .execute(&state.db.write)
            .await?;
            publish(&state, job_id).await.ok();
            return Ok(());
        }

        let outcome = process_file(&state, job_id, &path, None, delete_source, &overrides).await;
        // One bad file never aborts a scan: record it, count it, keep going.
        if let Err(e) = record_outcome(&state, job_id, &path, &outcome).await {
            tracing::warn!(path = %path.display(), error = %e, "could not record ingest outcome");
        }
        publish(&state, job_id).await.ok();
    }

    sqlx::query(
        "UPDATE ingest_jobs SET state = 'done',
            finished_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?",
    )
    .bind(job_id)
    .execute(&state.db.write)
    .await?;
    publish(&state, job_id).await.ok();
    Ok(())
}

/// Walk the tree for FITS files, skipping the library's own directories so a
/// scan pointed at the library root does not try to re-import itself.
fn discover(root: &Path, library_root: &Path) -> Result<Vec<PathBuf>> {
    let canonical_library = library_root.canonicalize().ok();
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            if name.starts_with('.') && e.depth() > 0 {
                return false;
            }
            if e.file_type().is_dir() {
                if let (Some(lib), Ok(p)) = (&canonical_library, e.path().canonicalize()) {
                    // Never descend into our own managed tree.
                    if p.starts_with(lib) {
                        return false;
                    }
                }
            }
            true
        })
    {
        let entry = entry?;
        if entry.file_type().is_file() && library::is_fits_path(entry.path()) {
            out.push(entry.into_path());
        }
    }
    out.sort();
    Ok(out)
}

/// What happened to one file.
#[derive(Debug)]
pub enum ItemOutcome {
    Imported { frame_id: i64 },
    Duplicate { frame_id: i64 },
    /// Deliberately not imported: a focus frame, an alignment exposure, a
    /// tile-compressed file we cannot read.
    Skipped { reason: String },
    Failed { stage: &'static str, error: String },
}

impl ItemOutcome {
    fn state(&self) -> &'static str {
        match self {
            ItemOutcome::Imported { .. } => "committed",
            ItemOutcome::Duplicate { .. } => "duplicate",
            ItemOutcome::Skipped { .. } => "skipped",
            ItemOutcome::Failed { .. } => "failed",
        }
    }
}

type Outcome = Result<ItemOutcome>;

async fn record_outcome(
    state: &AppState,
    job_id: i64,
    source: &Path,
    outcome: &Outcome,
) -> Result<()> {
    let (item_state, frame_id, stage, error) = match outcome {
        Ok(o) => match o {
            ItemOutcome::Imported { frame_id } | ItemOutcome::Duplicate { frame_id } => {
                (o.state(), Some(*frame_id), None, None)
            }
            ItemOutcome::Skipped { reason } => (o.state(), None, None, Some(reason.clone())),
            ItemOutcome::Failed { stage, error } => {
                (o.state(), None, Some(*stage), Some(error.clone()))
            }
        },
        Err(e) => ("failed", None, Some("unknown"), Some(e.to_string())),
    };

    sqlx::query(
        "INSERT INTO ingest_items (job_id, source_path, state, frame_id, stage_failed, error, attempts)
         VALUES (?, ?, ?, ?, ?, ?, 1)
         ON CONFLICT(job_id, source_path) DO UPDATE SET
             state = excluded.state, frame_id = excluded.frame_id,
             stage_failed = excluded.stage_failed, error = excluded.error,
             attempts = ingest_items.attempts + 1,
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')",
    )
    .bind(job_id)
    .bind(source.to_string_lossy().to_string())
    .bind(item_state)
    .bind(frame_id)
    .bind(stage)
    .bind(error)
    .execute(&state.db.write)
    .await?;

    let column = match item_state {
        "committed" => "imported",
        "duplicate" => "duplicates",
        "skipped" => "skipped",
        _ => "failed",
    };
    sqlx::query(&format!(
        "UPDATE ingest_jobs SET processed = processed + 1, {column} = {column} + 1 WHERE id = ?"
    ))
    .bind(job_id)
    .execute(&state.db.write)
    .await?;
    Ok(())
}

async fn publish(state: &AppState, job_id: i64) -> Result<()> {
    let p = job_progress(state, job_id).await?;
    // A send error just means nobody is watching.
    let _ = state.ingest.progress.send(p);
    Ok(())
}

pub async fn job_progress(state: &AppState, job_id: i64) -> Result<JobProgress> {
    let r = sqlx::query(
        "SELECT state, total, processed, imported, duplicates, skipped, failed, error
         FROM ingest_jobs WHERE id = ?",
    )
    .bind(job_id)
    .fetch_one(&state.db.read)
    .await?;
    Ok(JobProgress {
        job_id,
        state: r.get(0),
        total: r.get(1),
        processed: r.get(2),
        imported: r.get(3),
        duplicates: r.get(4),
        skipped: r.get(5),
        failed: r.get(6),
        current_path: None,
        error: r.get(7),
    })
}

// ── The per-file pipeline ────────────────────────────────────────────────────

async fn process_file(
    state: &AppState,
    job_id: i64,
    source: &Path,
    original_name: Option<&str>,
    delete_source: bool,
    overrides: &ImportOverrides,
) -> Outcome {
    // ── hash ─────────────────────────────────────────────────────────────────
    let source_owned = source.to_path_buf();
    let hash = match tokio::task::spawn_blocking(move || library::hash_file(&source_owned)).await? {
        Ok(h) => h,
        Err(e) => {
            return Ok(ItemOutcome::Failed {
                stage: "hashing",
                error: e.to_string(),
            });
        }
    };

    // ── dedup ────────────────────────────────────────────────────────────────
    // The cheapest possible early exit: re-scanning an already-imported folder
    // costs only the hash pass.
    if let Some(row) = sqlx::query("SELECT id, path, materialized FROM frames WHERE content_hash = ?")
        .bind(&hash)
        .fetch_optional(&state.db.read)
        .await?
    {
        let frame_id: i64 = row.get(0);
        let path: String = row.get(1);
        let materialized: i64 = row.get(2);

        // Known hash but the file is gone from the tree: a restored-from-backup
        // situation. Re-materialize rather than reporting a useless duplicate.
        let missing = !state.config.library_root.join(&path).exists();
        if materialized == 0 || missing {
            let rel = PathBuf::from(&path);
            let root = state.config.library_root.clone();
            let staging = state.config.staging_dir();
            let src = source.to_path_buf();
            let h = hash.clone();
            tokio::task::spawn_blocking(move || {
                library::materialize(&root, &staging, &src, &rel, &h, false)
            })
            .await??;
            sqlx::query("UPDATE frames SET materialized = 1 WHERE id = ?")
                .bind(frame_id)
                .execute(&state.db.write)
                .await?;
            return Ok(ItemOutcome::Imported { frame_id });
        }

        // A genuine duplicate. Note where it was seen and leave the user's file
        // exactly where it is — deleting someone's original because we happen to
        // already hold a copy is not ours to decide.
        sqlx::query(
            "INSERT INTO duplicate_sightings (content_hash, frame_id, source_path) VALUES (?, ?, ?)",
        )
        .bind(&hash)
        .bind(frame_id)
        .bind(source.to_string_lossy().to_string())
        .execute(&state.db.write)
        .await?;
        return Ok(ItemOutcome::Duplicate { frame_id });
    }

    // ── parse ────────────────────────────────────────────────────────────────
    let source_owned = source.to_path_buf();
    let path_hint = original_name
        .map(|n| n.to_string())
        .unwrap_or_else(|| source.to_string_lossy().to_string());
    let hint = path_hint.clone();

    let _permit = state.ingest.cpu.acquire().await?;
    let parsed = tokio::task::spawn_blocking(move || read_header(&source_owned, &hint)).await?;
    drop(_permit);

    let (meta, cards) = match parsed {
        Ok(v) => v,
        Err(e) => {
            return Ok(ItemOutcome::Failed {
                stage: "parsing",
                error: e.to_string(),
            });
        }
    };

    if let Some(reason) = meta.skip_reason {
        return Ok(ItemOutcome::Skipped {
            reason: reason.to_string(),
        });
    }
    let Some(frame_type) = meta.frame_type else {
        return Ok(ItemOutcome::Skipped {
            reason: "could not determine whether this is a light, dark, flat or bias".into(),
        });
    };
    // A frame with no DATE-OBS normally cannot be placed in a session at all.
    // An explicit date makes it importable: noon UTC on the stated night is a
    // deliberately neutral stand-in, and `night_of` is forced separately below
    // rather than derived from it.
    let date_obs = match meta.date_obs_utc.clone() {
        Some(d) => d,
        None => match &overrides.night_of {
            Some(night) => format!("{night}T12:00:00.000Z"),
            None => {
                return Ok(ItemOutcome::Failed {
                    stage: "parsing",
                    error: "no usable DATE-OBS; set a date on the import form to file these frames anyway"
                        .into(),
                });
            }
        },
    };

    // ── resolve ──────────────────────────────────────────────────────────────
    let resolved = match resolve_context(state, &meta, frame_type, &date_obs, overrides).await {
        Ok(r) => r,
        Err(e) => {
            return Ok(ItemOutcome::Failed {
                stage: "resolve",
                error: e.to_string(),
            });
        }
    };

    let file_size = std::fs::metadata(source).map(|m| m.len() as i64).unwrap_or(0);
    let parts = PathParts {
        frame_type,
        target: resolved.target_name.clone(),
        panel_index: resolved.panel_index,
        night_of: Some(resolved.night_of.clone()),
        train: resolved.train_name.clone(),
        filter: resolved.filter_name.clone(),
        camera: resolved.camera.name.clone(),
        bin_x: meta.bin_x as i64,
        bin_y: meta.bin_y as i64,
        gain: meta.gain,
        offset_adu: meta.offset_adu,
        readout_mode: meta.readout_mode.clone(),
        exposure_s: meta.exposure_s.unwrap_or(0.0),
        set_temp_c: meta.set_temp_c,
        camera_is_cooled: resolved.camera.is_cooled,
        date_obs_utc: date_obs.clone(),
        content_hash: hash.clone(),
    };
    let relative = library::frame_path(&parts);

    // ── commit, then materialize ─────────────────────────────────────────────
    // See the module docs: the row goes in first with materialized = 0.
    let frame_id = match insert_frame(
        state, &meta, frame_type, &resolved, &hash, &relative, file_size, source, &date_obs, &cards,
    )
    .await
    {
        Ok(id) => id,
        Err(e) => {
            return Ok(ItemOutcome::Failed {
                stage: "commit",
                error: e.to_string(),
            });
        }
    };

    let root = state.config.library_root.clone();
    let staging = state.config.staging_dir();
    let src = source.to_path_buf();
    let rel = relative.clone();
    let h = hash.clone();
    let placed =
        tokio::task::spawn_blocking(move || {
            library::materialize(&root, &staging, &src, &rel, &h, delete_source)
        })
        .await?;

    match placed {
        Ok(_) => {
            sqlx::query("UPDATE frames SET materialized = 1 WHERE id = ?")
                .bind(frame_id)
                .execute(&state.db.write)
                .await?;
        }
        Err(e) => {
            // The row exists but the file does not. Remove the row rather than
            // leave a library entry pointing at nothing; the janitor would do
            // the same later, but doing it now keeps the summary honest.
            sqlx::query("DELETE FROM frames WHERE id = ?")
                .bind(frame_id)
                .execute(&state.db.write)
                .await?;
            let _ = library::quarantine(&state.config.library_root, job_id, &relative);
            return Ok(ItemOutcome::Failed {
                stage: "materialize",
                error: e.to_string(),
            });
        }
    }

    // ── defer the expensive work ─────────────────────────────────────────────
    state.ingest.defer(frame_id);
    Ok(ItemOutcome::Imported { frame_id })
}

/// Read just the header blocks. Memory-mapping a prefix means a 500-file scan
/// touches a few hundred kilobytes rather than tens of gigabytes.
fn read_header(path: &Path, path_hint: &str) -> Result<(FrameMeta, Vec<fits::Card>)> {
    let file = std::fs::File::open(path)?;
    let map = unsafe { memmap2::Mmap::map(&file) }?;
    let prefix = &map[..fits::HEADER_PREFIX_BYTES.min(map.len())];
    let header = fits::parse_header(prefix).context("parsing the FITS header")?;
    // Refuse tile-compressed files with a clear message instead of decoding
    // garbage from the compressed binary table.
    if header.get_bool("ZIMAGE").unwrap_or(false) {
        anyhow::bail!("tile-compressed FITS is not supported; run `funpack` on it first");
    }
    let meta = headers::extract(&header, Some(path_hint));
    Ok((meta, header.cards))
}

/// Everything the frame row needs that came from a lookup rather than the header.
struct Resolved {
    camera: resolve::CameraInfo,
    session_id: i64,
    night_of: String,
    train_id: Option<i64>,
    train_name: Option<String>,
    filter_id: Option<i64>,
    filter_name: Option<String>,
    target_id: Option<i64>,
    target_name: Option<String>,
    panel_id: Option<i64>,
    panel_index: Option<i64>,
    /// Panel a flat set belongs to. Recorded on the calibration group rather
    /// than the frame, since a panel is a property of the set.
    group_panel_id: Option<i64>,
    pixel_scale_asec: Option<f64>,
    fov_w_deg: Option<f64>,
    fov_h_deg: Option<f64>,
    /// The header's confidence, credited back for anything the user overrode.
    confidence: f64,
    needs_review: bool,
}

async fn resolve_context(
    state: &AppState,
    meta: &FrameMeta,
    frame_type: FrameType,
    date_obs: &str,
    overrides: &ImportOverrides,
) -> Result<Resolved> {
    let db = &state.db;

    let camera_id = resolve::get_or_create_camera(db, meta).await?;
    let camera = resolve::camera_info(&db.read, camera_id).await?;

    let site_id = resolve::resolve_site(db, meta.site_lat_deg, meta.site_lon_deg).await?;
    let tz = resolve::site_timezone(&db.read, site_id).await;
    let observed: DateTime<Utc> = date_obs
        .parse()
        .with_context(|| format!("parsing observation time {date_obs}"))?;
    // An explicit date is the user asserting which night these frames belong to,
    // which is exactly what a session is. It overrides the noon-boundary rule
    // rather than feeding into it.
    let night_of = overrides
        .night_of
        .clone()
        .unwrap_or_else(|| resolve::night_of(observed, &tz));
    let session_id = resolve::get_or_create_session(db, &night_of, site_id, date_obs).await?;

    // Plate scale: prefer what a plate solve measured over what the header
    // claims the focal length is, because FOCALLEN is typically the nominal
    // value with any reducer ignored.
    let pixel_size = meta.pixel_size_um.or(camera.pixel_size_um);
    let pixel_scale_asec = meta.wcs_scale_asec.or_else(|| {
        match (pixel_size, meta.focal_length_mm) {
            (Some(px), Some(fl)) => {
                astro_core::model::angle::pixel_scale_asec(px, meta.bin_x, fl)
            }
            _ => None,
        }
    });
    let effective_focal = match (pixel_size, meta.wcs_scale_asec) {
        (Some(px), Some(scale)) => {
            astro_core::model::angle::focal_length_from_scale(px, meta.bin_x, scale)
        }
        _ => meta.focal_length_mm,
    };

    let fov_w_deg = pixel_scale_asec
        .zip(meta.width_px)
        .map(|(s, w)| s * w as f64 / 3600.0);
    let fov_h_deg = pixel_scale_asec
        .zip(meta.height_px)
        .map(|(s, h)| s * h as f64 / 3600.0);

    // Darks and bias are taken with the shutter closed: no train, no filter, no
    // target. Attaching any of those would be noise at best and a false
    // calibration match at worst.
    let wants_optics = matches!(
        frame_type,
        FrameType::Light | FrameType::Flat | FrameType::DarkFlat
    );

    let (train_id, train_name) = if wants_optics {
        let telescope_id = resolve::get_or_create_telescope(db, meta).await?;
        let id = resolve::get_or_create_train(db, telescope_id, camera_id, effective_focal).await?;
        let name: String = sqlx::query("SELECT name FROM optical_trains WHERE id = ?")
            .bind(id)
            .fetch_one(&db.read)
            .await?
            .get(0);
        (Some(id), Some(name))
    } else {
        (None, None)
    };

    let (filter_id, filter_name) = if wants_optics {
        let id = resolve::get_or_create_filter(db, meta.filter_text.as_deref()).await?;
        let name: String = sqlx::query("SELECT name FROM filters WHERE id = ?")
            .bind(id)
            .fetch_one(&db.read)
            .await?
            .get(0);
        (Some(id), Some(name))
    } else {
        (None, None)
    };

    // Credit back the uncertainty the user resolved for us. A frame imported
    // *because* the date was supplied should not then be queued to ask about
    // that very date.
    let mut confidence = meta.confidence;
    if overrides.night_of.is_some() && meta.date_obs_utc.is_none() {
        confidence = (confidence + headers::MISSING_DATE_PENALTY).min(1.0);
    }
    let mut needs_review = confidence < FrameMeta::REVIEW_THRESHOLD;

    // Flats resolve a panel too, when their name carries one — people who shoot
    // per-panel flats want them matched per panel. The panel is recorded on the
    // calibration *group* rather than the frame row, so only lights ever carry a
    // target or panel of their own.
    let (target_id, target_name, panel_id, panel_index) =
        if matches!(frame_type, FrameType::Light | FrameType::Flat) {
            resolve_target(state, meta, fov_w_deg, fov_h_deg, overrides, &mut needs_review).await?
        } else {
            (None, None, None, None)
        };

    let (frame_target_id, frame_panel_id, group_panel_id) = match frame_type {
        FrameType::Light => (target_id, panel_id, None),
        FrameType::Flat => (None, None, panel_id),
        _ => (None, None, None),
    };

    Ok(Resolved {
        camera,
        session_id,
        night_of,
        train_id,
        train_name,
        filter_id,
        filter_name,
        target_id: frame_target_id,
        target_name,
        panel_id: frame_panel_id,
        panel_index,
        group_panel_id,
        pixel_scale_asec,
        fov_w_deg,
        fov_h_deg,
        confidence,
        needs_review,
    })
}

async fn resolve_target(
    state: &AppState,
    meta: &FrameMeta,
    fov_w_deg: Option<f64>,
    fov_h_deg: Option<f64>,
    overrides: &ImportOverrides,
    needs_review: &mut bool,
) -> Result<(Option<i64>, Option<String>, Option<i64>, Option<i64>)> {
    let db = &state.db;

    // An explicit target wins outright. This is the escape hatch for the single
    // least trustworthy field in a FITS header: OBJECT is routinely a sequence
    // name, a blank, or the target with the filter and panel baked into it.
    let mut target_id = None;
    // The panel number the name carried, if any. Kept separately from the target
    // so an overridden target still picks up the header's panel.
    let mut panel_from_name: Option<resolve::PanelRef> = None;

    if let Some(raw) = &overrides.target {
        if let Some(name) = resolve::parse_target_name(raw) {
            panel_from_name = name.panel.map(|index| resolve::PanelRef {
                index,
                label: name.panel_label.clone(),
            });
            target_id = Some(
                resolve::get_or_create_target(db, &name, meta.ra_j2000_deg, meta.dec_j2000_deg)
                    .await?,
            );
        }
    }

    // Otherwise the header's name, because it is what the user typed into their
    // sequence — and it is where capture software records the mosaic panel.
    if let Some(raw) = &meta.object_text {
        if let Some(name) = resolve::parse_target_name(raw) {
            if panel_from_name.is_none() {
                panel_from_name = name.panel.map(|index| resolve::PanelRef {
                    index,
                    label: name.panel_label.clone(),
                });
            }
            if target_id.is_none() {
                target_id = Some(
                    resolve::get_or_create_target(db, &name, meta.ra_j2000_deg, meta.dec_j2000_deg)
                        .await?,
                );
            }
        }
    }

    // No usable name but a plate solve: try to recognise the field.
    if target_id.is_none() {
        if let (Some(ra), Some(dec)) = (meta.ra_j2000_deg, meta.dec_j2000_deg) {
            if meta.coord_source.is_reliable() {
                let radius = fov_w_deg
                    .zip(fov_h_deg)
                    .map(|(w, h)| 0.5 * (w * w + h * h).sqrt())
                    .unwrap_or(0.5)
                    .max(0.5);
                target_id = resolve::find_target_by_position(&db.read, ra, dec, radius).await?;
            }
        }
        if target_id.is_some() {
            // Recognised by position alone: worth a human glance.
            *needs_review = true;
        }
    }

    let Some(target_id) = target_id else {
        *needs_review = true;
        return Ok((None, None, None, None));
    };

    let name: String = sqlx::query("SELECT name FROM targets WHERE id = ?")
        .bind(target_id)
        .fetch_one(&db.read)
        .await?
        .get(0);

    // Precedence: what the user said, then what the capture software recorded,
    // then — only as a last resort — clustering by where the scope was pointing.
    let explicit_panel = overrides
        .panel
        .map(|index| resolve::PanelRef {
            index,
            label: Some(format!("Panel {index}")),
        })
        .or(panel_from_name);

    let fov = fov_w_deg.zip(fov_h_deg).map(|(w, h)| w.min(h));
    let (panel_id, panel_flag) = resolve::assign_panel(
        db,
        target_id,
        meta.ra_j2000_deg,
        meta.dec_j2000_deg,
        fov,
        // Ticking "this is a mosaic" is the user answering, in advance, the
        // question the panel clustering would otherwise have to ask them.
        overrides.mosaic,
        explicit_panel,
    )
    .await?;
    if panel_flag {
        *needs_review = true;
    }

    let panel_index: i64 = sqlx::query("SELECT panel_index FROM mosaic_panels WHERE id = ?")
        .bind(panel_id)
        .fetch_one(&db.read)
        .await?
        .get(0);

    Ok((Some(target_id), Some(name), Some(panel_id), Some(panel_index)))
}

#[allow(clippy::too_many_arguments)]
async fn insert_frame(
    state: &AppState,
    meta: &FrameMeta,
    frame_type: FrameType,
    r: &Resolved,
    hash: &str,
    relative: &Path,
    file_size: i64,
    source: &Path,
    date_obs: &str,
    cards: &[fits::Card],
) -> Result<i64> {
    // One transaction for the frame, its header archive and its calibration
    // group membership, so a crash cannot leave a frame with half a header.
    let mut tx = state.db.write.begin().await?;

    let row = sqlx::query(
        "INSERT INTO frames (
            frame_type, content_hash, path, original_path, file_size, materialized,
            session_id, optical_train_id, camera_id, target_id, panel_id, filter_id,
            date_obs_utc, exposure_s, gain, offset_adu, readout_mode, bin_x, bin_y,
            width_px, height_px, bitpix, set_temp_c, ccd_temp_c, temp_source,
            roi_x, roi_y,
            ra_j2000_deg, dec_j2000_deg, coord_source, rotation_deg, pixel_scale_asec,
            fov_w_deg, fov_h_deg, airmass, altitude_deg, azimuth_deg,
            focal_length_mm, pixel_size_um, bayer_pattern, row_order,
            software, telescope_text, instrument_text, object_text, imagetyp_text, filter_text,
            auto_confidence, needs_review
         ) VALUES (
            ?, ?, ?, ?, ?, 0,
            ?, ?, ?, ?, ?, ?,
            ?, ?, ?, ?, ?, ?, ?,
            ?, ?, ?, ?, ?, ?,
            ?, ?,
            ?, ?, ?, ?, ?,
            ?, ?, ?, ?, ?,
            ?, ?, ?, ?,
            ?, ?, ?, ?, ?, ?,
            ?, ?
         ) RETURNING id",
    )
    .bind(frame_type.as_str())
    .bind(hash)
    .bind(relative.to_string_lossy().to_string())
    .bind(source.to_string_lossy().to_string())
    .bind(file_size)
    .bind(r.session_id)
    .bind(r.train_id)
    .bind(r.camera.id)
    .bind(r.target_id)
    .bind(r.panel_id)
    .bind(r.filter_id)
    .bind(date_obs)
    .bind(meta.exposure_s.unwrap_or(0.0))
    .bind(meta.gain)
    .bind(meta.offset_adu)
    .bind(&meta.readout_mode)
    .bind(meta.bin_x as i64)
    .bind(meta.bin_y as i64)
    .bind(meta.width_px.unwrap_or(0) as i64)
    .bind(meta.height_px.unwrap_or(0) as i64)
    .bind(meta.bitpix)
    .bind(meta.set_temp_c)
    .bind(meta.ccd_temp_c)
    .bind(meta.temp_source.as_str())
    .bind(meta.roi_x.map(|v| v as i64))
    .bind(meta.roi_y.map(|v| v as i64))
    .bind(meta.ra_j2000_deg)
    .bind(meta.dec_j2000_deg)
    .bind(meta.coord_source.as_str())
    .bind(meta.rotation_deg)
    .bind(r.pixel_scale_asec)
    .bind(r.fov_w_deg)
    .bind(r.fov_h_deg)
    .bind(meta.airmass)
    .bind(meta.altitude_deg)
    .bind(meta.azimuth_deg)
    .bind(meta.focal_length_mm)
    .bind(meta.pixel_size_um)
    .bind(meta.bayer_pattern.map(|b| b.as_str()))
    .bind(meta.row_order.map(|o| o.as_str()))
    .bind(&meta.software)
    .bind(&meta.telescope_text)
    .bind(&meta.instrument_text)
    .bind(&meta.object_text)
    .bind(&meta.imagetyp_text)
    .bind(&meta.filter_text)
    .bind(r.confidence)
    .bind(r.needs_review as i64)
    .fetch_one(&mut *tx)
    .await
    .context("inserting frame")?;
    let frame_id: i64 = row.get(0);

    // Archive every card verbatim. Cheap, and it means a parser fix months from
    // now can re-derive columns without re-reading files off a NAS.
    for card in cards {
        sqlx::query(
            "INSERT INTO frame_headers (frame_id, hdu, card_index, keyword, value, comment)
             VALUES (?, 0, ?, ?, ?, ?)",
        )
        .bind(frame_id)
        .bind(card.index as i64)
        .bind(&card.keyword)
        .bind(&card.value)
        .bind(&card.comment)
        .execute(&mut *tx)
        .await?;
    }

    // Lights have no group; calibration frames join or form one.
    if frame_type.is_calibration() {
        let group_id = upsert_calibration_group(&mut tx, meta, frame_type, r, date_obs).await?;
        sqlx::query("UPDATE frames SET calibration_group_id = ? WHERE id = ?")
            .bind(group_id)
            .bind(frame_id)
            .execute(&mut *tx)
            .await?;
    }

    // Stats are only meaningful for lights; mark the rest as not applicable so
    // the deferred worker does not keep picking them up.
    if frame_type != FrameType::Light {
        sqlx::query("UPDATE frames SET stats_state = 'na' WHERE id = ?")
            .bind(frame_id)
            .execute(&mut *tx)
            .await?;
    }

    tx.commit().await?;
    Ok(frame_id)
}

/// Find or create the calibration group this frame belongs to.
///
/// This is where the cooled/uncooled dark rule is encoded structurally rather
/// than as application logic: an **uncooled** dark group carries a `session_id`,
/// so each night forms its own group and cross-session reuse is impossible by
/// construction. A **cooled** dark group has `session_id` NULL, so frames from
/// many nights accumulate into the one reusable dark library entry.
async fn upsert_calibration_group(
    tx: &mut sqlx::SqliteConnection,
    meta: &FrameMeta,
    frame_type: FrameType,
    r: &Resolved,
    date_obs: &str,
) -> Result<i64> {
    let session_scoped = match frame_type {
        // Flats and dark-flats describe one night's optical state.
        FrameType::Flat | FrameType::DarkFlat => true,
        FrameType::Dark => !r.camera.is_cooled,
        // Bias is exposure- and temperature-independent, so it is always reusable.
        FrameType::Bias => false,
        FrameType::Light => unreachable!("lights do not form calibration groups"),
    };
    let session_id = session_scoped.then_some(r.session_id);

    let sig = astro_core::calibration::CalibSignature {
        camera_id: r.camera.id,
        bin_x: meta.bin_x,
        bin_y: meta.bin_y,
        gain: meta.gain,
        offset_adu: meta.offset_adu,
        width_px: meta.width_px.unwrap_or(0),
        height_px: meta.height_px.unwrap_or(0),
        readout_mode: meta.readout_mode.clone(),
    }
    .to_key();

    // Bias exposure varies in the noise (0.0001 vs 0.000032), which would
    // fragment the group; it is irrelevant to bias anyway.
    let exposure = (frame_type != FrameType::Bias)
        .then(|| meta.exposure_s.unwrap_or(0.0));

    let row = sqlx::query(
        "INSERT INTO calibration_groups
            (group_type, calib_sig, camera_id, session_id, optical_train_id, filter_id,
             exposure_s, set_temp_c, frame_count, first_obs_utc, last_obs_utc, rotation_deg,
             panel_id)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?, ?, ?)
         ON CONFLICT (group_type, calib_sig, COALESCE(session_id, -1),
                      COALESCE(optical_train_id, -1), COALESCE(filter_id, -1),
                      COALESCE(exposure_s, -1.0), COALESCE(set_temp_c, -999.0),
                      COALESCE(panel_id, -1))
         DO UPDATE SET
             frame_count   = calibration_groups.frame_count + 1,
             first_obs_utc = MIN(calibration_groups.first_obs_utc, excluded.first_obs_utc),
             last_obs_utc  = MAX(calibration_groups.last_obs_utc,  excluded.last_obs_utc)
         RETURNING id",
    )
    .bind(frame_type.as_str())
    .bind(&sig)
    .bind(r.camera.id)
    .bind(session_id)
    .bind(r.train_id)
    .bind(r.filter_id)
    .bind(exposure)
    .bind(meta.set_temp_c)
    .bind(date_obs)
    .bind(date_obs)
    .bind(meta.rotation_deg)
    .bind(r.group_panel_id)
    .fetch_one(&mut *tx)
    .await
    .context("upserting calibration group")?;
    Ok(row.get(0))
}

// ── Deferred work: thumbnails and quality stats ──────────────────────────────

async fn process_deferred(state: &AppState, frame_id: i64) -> Result<()> {
    let row = sqlx::query(
        "SELECT f.path, f.content_hash, f.frame_type, f.bayer_pattern, f.row_order,
                f.pixel_scale_asec, c.full_well_adu, f.thumb_state, f.stats_state
         FROM frames f JOIN cameras c ON c.id = f.camera_id
         WHERE f.id = ?",
    )
    .bind(frame_id)
    .fetch_optional(&state.db.read)
    .await?;
    let Some(row) = row else { return Ok(()) };

    let path: String = row.get(0);
    let hash: String = row.get(1);
    let frame_type: String = row.get(2);
    let bayer: Option<String> = row.get(3);
    let row_order: Option<String> = row.get(4);
    let pixel_scale: Option<f64> = row.get(5);
    let full_well: Option<f64> = row.get(6);

    let absolute = state.config.library_root.join(&path);
    let is_light = frame_type == "light";

    let _permit = state.ingest.cpu.acquire().await?;
    let opts_bayer = bayer.as_deref().and_then(|b| b.parse().ok());
    let opts_row_order = match row_order.as_deref() {
        Some("BOTTOM-UP") => Some(astro_core::model::RowOrder::BottomUp),
        Some("TOP-DOWN") => Some(astro_core::model::RowOrder::TopDown),
        _ => None,
    };

    let started = std::time::Instant::now();
    let computed = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, Option<stats::FrameStats>)> {
        let file = std::fs::File::open(&absolute)
            .with_context(|| format!("opening {} for measurement", absolute.display()))?;
        let map = unsafe { memmap2::Mmap::map(&file) }?;
        let header = fits::parse_header(&map)?;
        let image = fits::read_image(&map, &header)?;

        let thumb = stats::render_thumbnail(
            &image,
            &ThumbOptions {
                row_order: opts_row_order,
                bayer: opts_bayer,
                ..Default::default()
            },
        )?;

        // Only lights get star measurements: HFR on a dark frame is meaningless.
        let measured = is_light.then(|| {
            stats::measure(
                &image,
                &StatsOptions {
                    bayer: opts_bayer,
                    pixel_scale_asec: pixel_scale,
                    saturation_adu: full_well.map(|v| v as f32),
                },
            )
        });
        Ok((thumb, measured))
    })
    .await?;
    drop(_permit);

    let (thumb, measured) = computed?;
    let elapsed_ms = started.elapsed().as_millis() as i64;

    let thumb_rel = library::thumb_path(&hash);
    library::write_atomic(&state.config.library_root, &thumb_rel, &thumb)?;

    let thumb_version: i64 = state.db.setting("thumb_version", 1i64).await;
    sqlx::query("UPDATE frames SET thumb_state = 'ok', thumb_version = ? WHERE id = ?")
        .bind(thumb_version)
        .bind(frame_id)
        .execute(&state.db.write)
        .await?;

    if let Some(s) = measured {
        sqlx::query(
            "INSERT INTO frame_quality (
                frame_id, star_count, hfr_px, hfr_mad_px, fwhm_px, fwhm_arcsec,
                eccentricity, eccentricity_p90, background_median, background_sigma,
                snr_estimate, saturated_fraction, min_adu, max_adu, mean_adu,
                detection_bin, detector_version, computed_ms
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(frame_id) DO UPDATE SET
                star_count = excluded.star_count, hfr_px = excluded.hfr_px,
                hfr_mad_px = excluded.hfr_mad_px, fwhm_px = excluded.fwhm_px,
                fwhm_arcsec = excluded.fwhm_arcsec, eccentricity = excluded.eccentricity,
                eccentricity_p90 = excluded.eccentricity_p90,
                background_median = excluded.background_median,
                background_sigma = excluded.background_sigma,
                snr_estimate = excluded.snr_estimate,
                saturated_fraction = excluded.saturated_fraction,
                min_adu = excluded.min_adu, max_adu = excluded.max_adu,
                mean_adu = excluded.mean_adu, detection_bin = excluded.detection_bin,
                detector_version = excluded.detector_version, computed_ms = excluded.computed_ms",
        )
        .bind(frame_id)
        .bind(s.star_count as i64)
        .bind(s.hfr_px)
        .bind(s.hfr_mad_px)
        .bind(s.fwhm_px)
        .bind(s.fwhm_arcsec)
        .bind(s.eccentricity)
        .bind(s.eccentricity_p90)
        .bind(s.background_median)
        .bind(s.background_sigma)
        .bind(s.snr_estimate)
        .bind(s.saturated_fraction)
        .bind(s.min_adu)
        .bind(s.max_adu)
        .bind(s.mean_adu)
        .bind(s.detection_bin as i64)
        .bind(stats::DETECTOR_VERSION)
        .bind(elapsed_ms)
        .execute(&state.db.write)
        .await?;

        sqlx::query("UPDATE frames SET stats_state = 'ok' WHERE id = ?")
            .bind(frame_id)
            .execute(&state.db.write)
            .await?;
    }

    Ok(())
}

// ── Startup reconciliation ───────────────────────────────────────────────────

/// Clean up after an unclean shutdown.
///
/// Any frame row left at `materialized = 0` either has its file waiting at the
/// recorded path (finish the job) or does not (drop the row). Also re-queues
/// anything whose thumbnail or statistics never completed.
pub async fn reconcile(state: &AppState) -> Result<()> {
    let pending = sqlx::query("SELECT id, path FROM frames WHERE materialized = 0")
        .fetch_all(&state.db.read)
        .await?;

    let mut completed = 0;
    let mut dropped = 0;
    for row in pending {
        let id: i64 = row.get(0);
        let path: String = row.get(1);
        if state.config.library_root.join(&path).exists() {
            sqlx::query("UPDATE frames SET materialized = 1 WHERE id = ?")
                .bind(id)
                .execute(&state.db.write)
                .await?;
            completed += 1;
        } else {
            sqlx::query("DELETE FROM frames WHERE id = ?")
                .bind(id)
                .execute(&state.db.write)
                .await?;
            dropped += 1;
        }
    }
    if completed > 0 || dropped > 0 {
        tracing::info!(completed, dropped, "reconciled interrupted imports");
    }

    // Clear the staging directory: anything left there belongs to an import
    // that will never finish.
    if let Ok(entries) = std::fs::read_dir(state.config.staging_dir()) {
        for e in entries.flatten() {
            let _ = std::fs::remove_file(e.path());
        }
    }

    // A job marked running when the process died is not running any more.
    sqlx::query(
        "UPDATE ingest_jobs SET state = 'failed', error = 'interrupted by server restart',
            finished_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE state IN ('queued', 'discovering', 'running')",
    )
    .execute(&state.db.write)
    .await?;

    // Re-queue deferred work that never ran.
    let todo = sqlx::query(
        "SELECT id FROM frames
         WHERE materialized = 1 AND (thumb_state = 'pending' OR stats_state = 'pending')
         LIMIT 5000",
    )
    .fetch_all(&state.db.read)
    .await?;
    for row in &todo {
        state.ingest.defer(row.get(0));
    }
    if !todo.is_empty() {
        tracing::info!(count = todo.len(), "re-queued pending thumbnails and statistics");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db::Db;
    use clap::Parser;
    use std::collections::HashMap;

    /// A test harness: an in-memory database plus a real temporary library tree,
    /// since the ingest pipeline's job is largely to move files around.
    struct Harness {
        state: AppState,
        _dir: tempfile::TempDir,
        source: PathBuf,
    }

    impl Harness {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let library = dir.path().join("library");
            let source = dir.path().join("captures");
            std::fs::create_dir_all(&source).unwrap();

            let config = Config::parse_from([
                "astro-server",
                "--library-root",
                library.to_str().unwrap(),
            ]);
            for d in [
                config.library_root.clone(),
                config.data_dir(),
                config.staging_dir(),
                config.thumbs_dir(),
            ] {
                std::fs::create_dir_all(d).unwrap();
            }

            let (ingest, _rx) = spawn(1);
            Harness {
                state: AppState {
                    db: Db::open_in_memory().await.unwrap(),
                    config: Arc::new(config),
                    ingest,
                },
                _dir: dir,
                source,
            }
        }

        /// Write a synthetic FITS file into the fake capture directory.
        fn write_frame(&self, relative: &str, cards: &[(&str, &str)]) -> PathBuf {
            let path = self.source.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, build_fits(cards)).unwrap();
            path
        }

        async fn scan(&self) -> Result<i64> {
            self.scan_from(self.source.clone(), false).await
        }

        async fn scan_from(&self, root: PathBuf, delete_source: bool) -> Result<i64> {
            self.scan_with(root, delete_source, ImportOverrides::default())
                .await
        }

        async fn scan_overridden(&self, overrides: ImportOverrides) -> Result<i64> {
            self.scan_with(self.source.clone(), false, overrides).await
        }

        async fn scan_with(
            &self,
            root: PathBuf,
            delete_source: bool,
            overrides: ImportOverrides,
        ) -> Result<i64> {
            let job_id = start_scan(self.state.clone(), root, delete_source, overrides).await?;
            // start_scan spawns the job; wait for it to reach a terminal state.
            for _ in 0..600 {
                let p = job_progress(&self.state, job_id).await?;
                if matches!(p.state.as_str(), "done" | "failed" | "cancelled") {
                    return Ok(job_id);
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            anyhow::bail!("scan job did not finish in time");
        }

        async fn progress(&self, job_id: i64) -> JobProgress {
            job_progress(&self.state, job_id).await.unwrap()
        }

        async fn count(&self, sql: &str) -> i64 {
            sqlx::query_scalar(sql)
                .fetch_one(&self.state.db.read)
                .await
                .unwrap()
        }
    }

    /// Build a small but structurally valid FITS file: header blocks plus a
    /// 16x16 unsigned-16 image, sized so `NAXIS1`/`NAXIS2` and the data agree.
    fn build_fits(extra: &[(&str, &str)]) -> Vec<u8> {
        let overrides: HashMap<&str, &str> = extra.iter().copied().collect();
        let mut cards: Vec<(&str, &str)> = vec![
            ("SIMPLE", "T"),
            ("BITPIX", "16"),
            ("NAXIS", "2"),
            ("NAXIS1", "16"),
            ("NAXIS2", "16"),
            ("BZERO", "32768"),
            ("BSCALE", "1"),
        ];
        for (k, v) in extra {
            cards.push((k, v));
        }
        let _ = overrides;

        let mut bytes = fits::build_header_blocks(&cards);
        // Deterministic pixel values, varied enough that two frames differing
        // only in a header card still hash differently via that header.
        for i in 0..(16 * 16) {
            // i16::MIN is physical 0 once BZERO=32768 is applied.
            let v = i16::MIN + (i % 97) as i16;
            bytes.extend_from_slice(&v.to_be_bytes());
        }
        bytes
    }

    fn light(date: &str, filter: &str, exposure: &str) -> Vec<(&'static str, String)> {
        vec![
            ("IMAGETYP", "'Light Frame'".to_string()),
            ("DATE-OBS", format!("'{date}'")),
            ("EXPTIME", exposure.to_string()),
            ("GAIN", "100".to_string()),
            ("OFFSET", "30".to_string()),
            ("XBINNING", "1".to_string()),
            ("YBINNING", "1".to_string()),
            ("SET-TEMP", "-10.0".to_string()),
            ("CCD-TEMP", "-10.0".to_string()),
            ("FILTER", format!("'{filter}'")),
            ("OBJECT", "'M 31'".to_string()),
            ("INSTRUME", "'ZWO ASI2600MM Pro'".to_string()),
            ("TELESCOP", "'Esprit 100'".to_string()),
            ("FOCALLEN", "550.0".to_string()),
            ("XPIXSZ", "3.76".to_string()),
            ("ROWORDER", "'BOTTOM-UP'".to_string()),
            ("OBJCTRA", "'00 42 44.3'".to_string()),
            ("OBJCTDEC", "'+41 16 09'".to_string()),
            ("SWCREATE", "'Ekos 3.7.0'".to_string()),
        ]
    }

    fn as_cards<'a>(v: &'a [(&'static str, String)]) -> Vec<(&'a str, &'a str)> {
        v.iter().map(|(k, val)| (*k, val.as_str())).collect()
    }

    /// Rewrite a card set to describe an uncooled camera: no setpoint, and a
    /// model name with no "Pro" in it. Both signals have to go, since either one
    /// on its own would make the importer guess "cooled".
    fn uncooled(mut cards: Vec<(&'static str, String)>) -> Vec<(&'static str, String)> {
        cards.retain(|(k, _)| *k != "SET-TEMP");
        for (k, v) in cards.iter_mut() {
            if *k == "INSTRUME" {
                *v = "'ZWO ASI178MM'".to_string();
            }
        }
        cards
    }

    // ── The scan ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn a_scan_imports_lights_and_files_them_in_the_managed_tree() {
        let h = Harness::new().await;
        let cards = light("2026-07-25T22:14:03.250", "Ha", "300.0");
        h.write_frame("Light/M31/frame_001.fits", &as_cards(&cards));

        let job = h.scan().await.unwrap();
        let p = h.progress(job).await;
        assert_eq!((p.total, p.imported, p.failed), (1, 1, 0), "{p:?}");

        let row = sqlx::query(
            "SELECT path, frame_type, exposure_s, gain, materialized, target_id, filter_id
             FROM frames",
        )
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        let path: String = row.get(0);
        assert_eq!(row.get::<String, _>(1), "light");
        assert_eq!(row.get::<f64, _>(2), 300.0);
        assert_eq!(row.get::<i64, _>(3), 100);
        assert_eq!(row.get::<i64, _>(4), 1, "the file must be materialized");
        assert!(row.get::<Option<i64>, _>(5).is_some(), "target not resolved");

        assert!(
            path.starts_with("data/lights/m-31/p00/2026-07-25/"),
            "unexpected path {path}"
        );
        assert!(h.state.config.library_root.join(&path).exists());
        // Copy is the default: the original is untouched.
        assert!(h.source.join("Light/M31/frame_001.fits").exists());
    }

    #[tokio::test]
    async fn every_header_card_is_archived() {
        let h = Harness::new().await;
        let cards = light("2026-07-25T22:14:03.250", "Ha", "300.0");
        h.write_frame("a.fits", &as_cards(&cards));
        h.scan().await.unwrap();

        let count = h.count("SELECT COUNT(*) FROM frame_headers").await;
        assert!(count >= cards.len() as i64, "only {count} cards archived");

        let value: String = sqlx::query_scalar(
            "SELECT value FROM frame_headers WHERE keyword = 'OBJECT'",
        )
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(value, "M 31");
    }

    #[tokio::test]
    async fn rescanning_the_same_folder_imports_nothing_new() {
        // The property that makes it safe to point the tool at a capture folder
        // repeatedly, which is exactly how it will be used.
        let h = Harness::new().await;
        for i in 0..3 {
            let cards = light(
                &format!("2026-07-25T22:1{i}:03.250"),
                "Ha",
                "300.0",
            );
            h.write_frame(&format!("f{i}.fits"), &as_cards(&cards));
        }

        let first = h.scan().await.unwrap();
        assert_eq!(h.progress(first).await.imported, 3);

        let second = h.scan().await.unwrap();
        let p = h.progress(second).await;
        assert_eq!(p.imported, 0);
        assert_eq!(p.duplicates, 3);
        assert_eq!(h.count("SELECT COUNT(*) FROM frames").await, 3);
    }

    #[tokio::test]
    async fn a_duplicate_never_touches_the_users_original_even_in_delete_mode() {
        let h = Harness::new().await;
        let cards = light("2026-07-25T22:14:03.250", "Ha", "300.0");
        h.write_frame("a.fits", &as_cards(&cards));
        h.scan().await.unwrap();

        // Re-present the same content from a second location, with delete-source on.
        let second_dir = h._dir.path().join("usb");
        std::fs::create_dir_all(&second_dir).unwrap();
        std::fs::write(second_dir.join("copy.fits"), build_fits(&as_cards(&cards))).unwrap();

        let job = h.scan_from(second_dir.clone(), true).await.unwrap();
        assert_eq!(h.progress(job).await.duplicates, 1);
        assert!(
            second_dir.join("copy.fits").exists(),
            "a file we already hold is still the user's file"
        );
    }

    #[tokio::test]
    async fn delete_source_removes_the_original_only_after_the_copy_verifies() {
        let h = Harness::new().await;
        let cards = light("2026-07-25T22:14:03.250", "Ha", "300.0");
        let src = h.write_frame("a.fits", &as_cards(&cards));

        let source_root = h.source.clone();
        h.scan_from(source_root, true).await.unwrap();

        assert!(!src.exists(), "the source should have been consumed");
        let path: String = sqlx::query_scalar("SELECT path FROM frames")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert!(h.state.config.library_root.join(path).exists());
    }

    // ── Frames that must not be imported ─────────────────────────────────────

    #[tokio::test]
    async fn focus_and_align_frames_are_skipped() {
        // Ekos writes these into the capture directory. Counting them as lights
        // would inflate every integration total in the library.
        let h = Harness::new().await;
        let mut good = light("2026-07-25T22:14:03.250", "Ha", "300.0");
        h.write_frame("good.fits", &as_cards(&good));

        for (i, kind) in ["Focus", "Align", "SNAPSHOT"].iter().enumerate() {
            good[0] = ("IMAGETYP", format!("'{kind}'"));
            good[1] = ("DATE-OBS", format!("'2026-07-25T23:0{i}:00.000'"));
            h.write_frame(&format!("junk{i}.fits"), &as_cards(&good));
        }

        let job = h.scan().await.unwrap();
        let p = h.progress(job).await;
        assert_eq!(p.total, 4);
        assert_eq!(p.imported, 1);
        assert_eq!(p.skipped, 3);
        assert_eq!(h.count("SELECT COUNT(*) FROM frames").await, 1);
    }

    #[tokio::test]
    async fn a_corrupt_file_fails_alone_without_aborting_the_scan() {
        let h = Harness::new().await;
        let cards = light("2026-07-25T22:14:03.250", "Ha", "300.0");
        h.write_frame("a.fits", &as_cards(&cards));
        std::fs::write(h.source.join("broken.fits"), b"this is not a FITS file at all").unwrap();
        let cards2 = light("2026-07-25T22:20:03.250", "Ha", "300.0");
        h.write_frame("c.fits", &as_cards(&cards2));

        let job = h.scan().await.unwrap();
        let p = h.progress(job).await;
        assert_eq!(p.total, 3);
        assert_eq!(p.imported, 2, "one bad file must not stop the others");
        assert_eq!(p.failed, 1);

        let stage: String = sqlx::query_scalar(
            "SELECT stage_failed FROM ingest_items WHERE state = 'failed'",
        )
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(stage, "parsing");
    }

    #[tokio::test]
    async fn a_scan_does_not_re_import_the_library_it_writes_to() {
        // Pointing a scan at a parent of the library would otherwise walk into
        // the managed tree and try to import everything a second time.
        let h = Harness::new().await;
        let cards = light("2026-07-25T22:14:03.250", "Ha", "300.0");
        h.write_frame("a.fits", &as_cards(&cards));
        h.scan().await.unwrap();

        let parent = h._dir.path().to_path_buf();
        let job = h.scan_from(parent, false).await.unwrap();
        let p = h.progress(job).await;
        assert_eq!(p.total, 1, "the library's own copy must not be discovered");
        assert_eq!(p.duplicates, 1);
    }

    // ── Calibration grouping: the cooled/uncooled rule ───────────────────────

    fn calibration(kind: &str, date: &str, exposure: &str) -> Vec<(&'static str, String)> {
        vec![
            ("IMAGETYP", format!("'{kind}'")),
            ("DATE-OBS", format!("'{date}'")),
            ("EXPTIME", exposure.to_string()),
            ("GAIN", "100".to_string()),
            ("OFFSET", "30".to_string()),
            ("SET-TEMP", "-10.0".to_string()),
            ("CCD-TEMP", "-10.0".to_string()),
            ("INSTRUME", "'ZWO ASI2600MM Pro'".to_string()),
        ]
    }

    #[tokio::test]
    async fn cooled_darks_from_two_nights_form_one_reusable_group() {
        let h = Harness::new().await;
        for (i, date) in ["2026-07-25T23:00:00.000", "2026-08-14T23:00:00.000"]
            .iter()
            .enumerate()
        {
            let c = calibration("Dark", date, "300.0");
            h.write_frame(&format!("d{i}.fits"), &as_cards(&c));
        }
        h.scan().await.unwrap();

        // The camera is cooled (SET-TEMP present), so the group carries no
        // session and accumulates across nights — this *is* the dark library.
        let groups = h
            .count("SELECT COUNT(*) FROM calibration_groups WHERE group_type = 'dark'")
            .await;
        assert_eq!(groups, 1, "cooled darks must share one group");

        let row = sqlx::query(
            "SELECT session_id, frame_count FROM calibration_groups WHERE group_type = 'dark'",
        )
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(row.get::<Option<i64>, _>(0), None);
        assert_eq!(row.get::<i64, _>(1), 2);

        // And they are filed in the reusable part of the tree.
        let path: String = sqlx::query_scalar("SELECT path FROM frames LIMIT 1")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert!(path.starts_with("data/darks/zwo"), "{path}");
    }

    #[tokio::test]
    async fn uncooled_darks_are_partitioned_per_session() {
        // Without a cooler the sensor tracks ambient, so a dark is only valid
        // for the night it was shot. The schema enforces that by putting the
        // session into the group's identity.
        let h = Harness::new().await;
        for (i, date) in ["2026-07-25T23:00:00.000", "2026-08-14T23:00:00.000"]
            .iter()
            .enumerate()
        {
            let c = uncooled(calibration("Dark", date, "300.0"));
            h.write_frame(&format!("d{i}.fits"), &as_cards(&c));
        }
        h.scan().await.unwrap();

        let is_cooled: i64 = sqlx::query_scalar("SELECT is_cooled FROM cameras LIMIT 1")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(is_cooled, 0);

        let groups = h
            .count("SELECT COUNT(*) FROM calibration_groups WHERE group_type = 'dark'")
            .await;
        assert_eq!(groups, 2, "each night must get its own uncooled dark group");

        let with_session = h
            .count("SELECT COUNT(*) FROM calibration_groups WHERE session_id IS NOT NULL")
            .await;
        assert_eq!(with_session, 2);

        let path: String = sqlx::query_scalar("SELECT path FROM frames LIMIT 1")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert!(
            path.starts_with("data/darks/session/"),
            "uncooled darks belong under session/: {path}"
        );
    }

    #[tokio::test]
    async fn darks_and_bias_get_no_target_train_or_filter() {
        let h = Harness::new().await;
        let d = calibration("Dark", "2026-07-25T23:00:00.000", "300.0");
        h.write_frame("d.fits", &as_cards(&d));
        let b = calibration("Bias", "2026-07-25T23:30:00.000", "0.001");
        h.write_frame("b.fits", &as_cards(&b));
        h.scan().await.unwrap();

        let leaked = h
            .count(
                "SELECT COUNT(*) FROM frames
                 WHERE frame_type IN ('dark','bias')
                   AND (target_id IS NOT NULL OR filter_id IS NOT NULL
                        OR optical_train_id IS NOT NULL)",
            )
            .await;
        assert_eq!(leaked, 0);
    }

    #[tokio::test]
    async fn a_full_session_of_lights_flats_darks_and_bias_lands_correctly() {
        let h = Harness::new().await;

        for i in 0..3 {
            let c = light(&format!("2026-07-25T22:{i}0:00.000"), "Ha", "300.0");
            h.write_frame(&format!("Light/l{i}.fits", ), &as_cards(&c));
        }
        for i in 0..2 {
            let mut c = light(&format!("2026-07-26T05:{i}0:00.000"), "Ha", "2.0");
            c[0] = ("IMAGETYP", "'Flat Frame'".to_string());
            h.write_frame(&format!("Flat/f{i}.fits"), &as_cards(&c));
        }
        for i in 0..2 {
            let c = calibration("Dark", &format!("2026-07-26T06:{i}0:00.000"), "300.0");
            h.write_frame(&format!("Dark/d{i}.fits"), &as_cards(&c));
        }
        let b = calibration("Bias", "2026-07-26T06:30:00.000", "0.001");
        h.write_frame("Bias/b.fits", &as_cards(&b));

        let job = h.scan().await.unwrap();
        let p = h.progress(job).await;
        assert_eq!((p.total, p.imported, p.failed), (8, 8, 0), "{p:?}");

        for (kind, expected) in [("light", 3), ("flat", 2), ("dark", 2), ("bias", 1)] {
            let n = h
                .count(&format!(
                    "SELECT COUNT(*) FROM frames WHERE frame_type = '{kind}'"
                ))
                .await;
            assert_eq!(n, expected, "wrong count for {kind}");
        }

        // Dawn flats and darks belong to the same session as the evening lights.
        let sessions = h.count("SELECT COUNT(*) FROM sessions").await;
        assert_eq!(sessions, 1, "the whole night must be one session");
        let night: String = sqlx::query_scalar("SELECT night_of FROM sessions")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(night, "2026-07-25");
    }

    // ── Matching, end to end ─────────────────────────────────────────────────

    #[tokio::test]
    async fn matching_pairs_lights_with_the_calibration_shot_alongside_them() {
        let h = Harness::new().await;

        for i in 0..2 {
            let c = light(&format!("2026-07-25T22:{i}0:00.000"), "Ha", "300.0");
            h.write_frame(&format!("l{i}.fits"), &as_cards(&c));
        }
        for i in 0..2 {
            let mut c = light(&format!("2026-07-26T05:{i}0:00.000"), "Ha", "2.0");
            c[0] = ("IMAGETYP", "'Flat Frame'".to_string());
            h.write_frame(&format!("f{i}.fits"), &as_cards(&c));
        }
        for i in 0..2 {
            let c = calibration("Dark", &format!("2026-07-26T06:{i}0:00.000"), "300.0");
            h.write_frame(&format!("d{i}.fits"), &as_cards(&c));
        }
        let b = calibration("Bias", "2026-07-26T06:30:00.000", "0.001");
        h.write_frame("b.fits", &as_cards(&b));
        h.scan().await.unwrap();

        let report = crate::matcher::run(&h.state.db, None).await.unwrap();
        assert_eq!(report.lights_considered, 2);

        for role in ["bias", "dark", "flat"] {
            let n = h
                .count(&format!(
                    "SELECT COUNT(*) FROM calibration_assignments WHERE role = '{role}'"
                ))
                .await;
            assert_eq!(n, 2, "expected both lights to get a {role}: {report:?}");
        }
    }

    #[tokio::test]
    async fn a_light_with_no_matching_dark_is_explained_not_silently_dropped() {
        // The user shot 180s lights but only 300s darks. The report has to say
        // so, because an empty result tells them nothing about what to do.
        let h = Harness::new().await;
        let c = light("2026-07-25T22:00:00.000", "Ha", "180.0");
        h.write_frame("l.fits", &as_cards(&c));
        let d = calibration("Dark", "2026-07-26T06:00:00.000", "300.0");
        h.write_frame("d.fits", &as_cards(&d));
        h.scan().await.unwrap();

        let report = crate::matcher::run(&h.state.db, None).await.unwrap();
        let dark_miss = report
            .unmatched
            .iter()
            .find(|u| u.role == "dark")
            .expect("the missing dark should be reported");
        let why = dark_miss.nearest_miss.as_deref().unwrap_or("");
        assert!(why.contains("300") && why.contains("180"), "unhelpful: {why}");
    }

    #[tokio::test]
    async fn an_uncooled_dark_from_another_night_is_refused_end_to_end() {
        let h = Harness::new().await;

        let c = uncooled(light("2026-08-14T22:00:00.000", "Ha", "300.0"));
        h.write_frame("l.fits", &as_cards(&c));

        // A dark from three weeks earlier, same settings, same sensor temperature.
        let d = uncooled(calibration("Dark", "2026-07-25T23:00:00.000", "300.0"));
        h.write_frame("d.fits", &as_cards(&d));
        h.scan().await.unwrap();

        let report = crate::matcher::run(&h.state.db, None).await.unwrap();
        let miss = report.unmatched.iter().find(|u| u.role == "dark");
        assert!(miss.is_some(), "an uncooled dark must not cross sessions");
        assert_eq!(
            h.count("SELECT COUNT(*) FROM calibration_assignments WHERE role='dark'")
                .await,
            0
        );
    }

    #[tokio::test]
    async fn a_cooled_dark_from_another_night_is_accepted_end_to_end() {
        // The mirror image of the previous test, and the reason the dark library
        // exists at all.
        let h = Harness::new().await;
        let c = light("2026-08-14T22:00:00.000", "Ha", "300.0");
        h.write_frame("l.fits", &as_cards(&c));
        let d = calibration("Dark", "2026-07-25T23:00:00.000", "300.0");
        h.write_frame("d.fits", &as_cards(&d));
        h.scan().await.unwrap();

        crate::matcher::run(&h.state.db, None).await.unwrap();
        assert_eq!(
            h.count("SELECT COUNT(*) FROM calibration_assignments WHERE role='dark'")
                .await,
            1
        );
    }

    #[tokio::test]
    async fn a_manual_assignment_survives_a_rematch() {
        let h = Harness::new().await;
        let c = light("2026-07-25T22:00:00.000", "Ha", "300.0");
        h.write_frame("l.fits", &as_cards(&c));
        let d = calibration("Dark", "2026-07-26T06:00:00.000", "300.0");
        h.write_frame("d.fits", &as_cards(&d));
        h.scan().await.unwrap();
        crate::matcher::run(&h.state.db, None).await.unwrap();

        sqlx::query(
            "UPDATE calibration_assignments SET is_pinned = 1, score = -1 WHERE role = 'dark'",
        )
        .execute(&h.state.db.write)
        .await
        .unwrap();

        crate::matcher::run(&h.state.db, None).await.unwrap();
        let score: f64 =
            sqlx::query_scalar("SELECT score FROM calibration_assignments WHERE role='dark'")
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        assert_eq!(score, -1.0, "a pinned choice must not be overwritten");
    }

    // ── Deferred work ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn deferred_processing_produces_a_thumbnail_and_marks_the_frame_done() {
        let h = Harness::new().await;
        let c = light("2026-07-25T22:00:00.000", "Ha", "300.0");
        h.write_frame("l.fits", &as_cards(&c));
        h.scan().await.unwrap();

        let (frame_id, hash): (i64, String) =
            sqlx::query_as("SELECT id, content_hash FROM frames")
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();

        // The frame is browsable before the pixels have been read at all.
        let pending: String =
            sqlx::query_scalar("SELECT thumb_state FROM frames WHERE id = ?")
                .bind(frame_id)
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        assert_eq!(pending, "pending");

        process_deferred(&h.state, frame_id).await.unwrap();

        let state: String = sqlx::query_scalar("SELECT thumb_state FROM frames WHERE id = ?")
            .bind(frame_id)
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(state, "ok");

        let thumb = h
            .state
            .config
            .library_root
            .join(library::thumb_path(&hash));
        assert!(thumb.exists(), "no thumbnail at {thumb:?}");
        assert!(std::fs::read(&thumb).unwrap().starts_with(&[0xFF, 0xD8]));

        // A 16x16 test frame has no stars, so the row exists with the shape
        // metrics left null rather than filled with noise.
        let stats_state: String =
            sqlx::query_scalar("SELECT stats_state FROM frames WHERE id = ?")
                .bind(frame_id)
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        assert_eq!(stats_state, "ok");
        let hfr: Option<f64> =
            sqlx::query_scalar("SELECT hfr_px FROM frame_quality WHERE frame_id = ?")
                .bind(frame_id)
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        assert_eq!(hfr, None);
    }

    #[tokio::test]
    async fn calibration_frames_are_not_queued_for_star_detection() {
        let h = Harness::new().await;
        let d = calibration("Dark", "2026-07-25T23:00:00.000", "300.0");
        h.write_frame("d.fits", &as_cards(&d));
        h.scan().await.unwrap();

        let state: String = sqlx::query_scalar("SELECT stats_state FROM frames")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(state, "na", "HFR on a dark frame is meaningless");
    }

    // ── Crash recovery ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn reconcile_completes_an_import_whose_flag_was_never_flipped() {
        // Simulates dying between the commit and the materialized update: the
        // file is in place, only the flag is stale.
        let h = Harness::new().await;
        let c = light("2026-07-25T22:00:00.000", "Ha", "300.0");
        h.write_frame("l.fits", &as_cards(&c));
        h.scan().await.unwrap();

        sqlx::query("UPDATE frames SET materialized = 0")
            .execute(&h.state.db.write)
            .await
            .unwrap();

        reconcile(&h.state).await.unwrap();

        let materialized: i64 = sqlx::query_scalar("SELECT materialized FROM frames")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(materialized, 1);
        assert_eq!(h.count("SELECT COUNT(*) FROM frames").await, 1);
    }

    #[tokio::test]
    async fn reconcile_drops_a_row_whose_file_never_landed() {
        // The other half: dying between the commit and the copy. The row points
        // at nothing, so it must go rather than haunt the library.
        let h = Harness::new().await;
        let c = light("2026-07-25T22:00:00.000", "Ha", "300.0");
        h.write_frame("l.fits", &as_cards(&c));
        h.scan().await.unwrap();

        let path: String = sqlx::query_scalar("SELECT path FROM frames")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        std::fs::remove_file(h.state.config.library_root.join(&path)).unwrap();
        sqlx::query("UPDATE frames SET materialized = 0")
            .execute(&h.state.db.write)
            .await
            .unwrap();

        reconcile(&h.state).await.unwrap();
        assert_eq!(h.count("SELECT COUNT(*) FROM frames").await, 0);
    }

    #[tokio::test]
    async fn reconcile_marks_interrupted_jobs_as_failed() {
        let h = Harness::new().await;
        sqlx::query("INSERT INTO ingest_jobs (kind, state) VALUES ('scan', 'running')")
            .execute(&h.state.db.write)
            .await
            .unwrap();

        reconcile(&h.state).await.unwrap();

        let state: String = sqlx::query_scalar("SELECT state FROM ingest_jobs")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(state, "failed");
    }

    // ── Import overrides ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn an_explicit_target_overrides_a_useless_object_header() {
        // The classic case: OBJECT holds the sequence name, not the object.
        let h = Harness::new().await;
        let mut c = light("2026-07-25T22:00:00.000", "Ha", "300.0");
        for (k, v) in c.iter_mut() {
            if *k == "OBJECT" {
                *v = "'Sequence 4'".to_string();
            }
        }
        h.write_frame("l.fits", &as_cards(&c));

        h.scan_overridden(ImportOverrides {
            target: Some("M 31".into()),
            ..Default::default()
        })
        .await
        .unwrap();

        let name: String = sqlx::query_scalar(
            "SELECT t.name FROM frames f JOIN targets t ON t.id = f.target_id",
        )
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(name, "M 31");
        // The bogus header name must not have created a target of its own.
        assert_eq!(h.count("SELECT COUNT(*) FROM targets").await, 1);
    }

    #[tokio::test]
    async fn an_explicit_target_does_not_touch_calibration_frames() {
        // Darks belong to a camera and flats to a train; giving them a target
        // would be meaningless and would break the schema's CHECK constraint.
        let h = Harness::new().await;
        let d = calibration("Dark", "2026-07-25T23:00:00.000", "300.0");
        h.write_frame("d.fits", &as_cards(&d));
        let mut f = light("2026-07-26T05:00:00.000", "Ha", "2.0");
        f[0] = ("IMAGETYP", "'Flat Frame'".to_string());
        h.write_frame("f.fits", &as_cards(&f));

        h.scan_overridden(ImportOverrides {
            target: Some("M 31".into()),
            ..Default::default()
        })
        .await
        .unwrap();

        let leaked = h
            .count(
                "SELECT COUNT(*) FROM frames
                 WHERE frame_type <> 'light' AND target_id IS NOT NULL",
            )
            .await;
        assert_eq!(leaked, 0);
    }

    #[tokio::test]
    async fn an_explicit_date_forces_the_session_regardless_of_the_header() {
        let h = Harness::new().await;
        let c = light("2026-07-25T22:00:00.000", "Ha", "300.0");
        h.write_frame("l.fits", &as_cards(&c));

        h.scan_overridden(ImportOverrides {
            night_of: Some("2026-01-02".into()),
            ..Default::default()
        })
        .await
        .unwrap();

        let night: String = sqlx::query_scalar("SELECT night_of FROM sessions")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(night, "2026-01-02");

        // The per-frame timestamp is real data and must survive untouched.
        let obs: String = sqlx::query_scalar("SELECT date_obs_utc FROM frames")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(obs, "2026-07-25T22:00:00.000Z");
    }

    #[tokio::test]
    async fn an_explicit_date_rescues_frames_with_no_date_obs() {
        // Without a date these are unimportable; with one they can be filed.
        let h = Harness::new().await;
        let mut c = light("ignored", "Ha", "300.0");
        c.retain(|(k, _)| *k != "DATE-OBS");
        h.write_frame("l.fits", &as_cards(&c));

        let job = h.scan().await.unwrap();
        assert_eq!(h.progress(job).await.failed, 1, "no date, no import");

        let job = h
            .scan_overridden(ImportOverrides {
                night_of: Some("2026-07-25".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        let p = h.progress(job).await;
        assert_eq!((p.imported, p.failed), (1, 0), "{p:?}");

        let night: String = sqlx::query_scalar("SELECT night_of FROM sessions")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(night, "2026-07-25");

        // And it must not then be queued to ask about the very date supplied.
        assert_eq!(
            h.count("SELECT COUNT(*) FROM frames WHERE needs_review = 1").await,
            0
        );
    }

    #[tokio::test]
    async fn a_malformed_date_is_rejected_before_the_job_starts() {
        let h = Harness::new().await;
        let err = h
            .scan_overridden(ImportOverrides {
                night_of: Some("25/07/2026".into()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("YYYY-MM-DD"), "{err}");
        assert_eq!(h.count("SELECT COUNT(*) FROM ingest_jobs").await, 0);
    }

    #[tokio::test]
    async fn mosaic_mode_creates_a_panel_per_pointing() {
        // Two pointings a degree apart. Without the flag this is a reframe and
        // gets flagged; with it, it is a two-panel mosaic.
        let h = Harness::new().await;
        for (i, (ra, dec)) in [("'00 42 44.3'", "'+41 16 09'"), ("'00 48 00.0'", "'+41 16 09'")]
            .iter()
            .enumerate()
        {
            let mut c = light(&format!("2026-07-25T22:{i}0:00.000"), "Ha", "300.0");
            for (k, v) in c.iter_mut() {
                if *k == "OBJCTRA" {
                    *v = ra.to_string();
                }
                if *k == "OBJCTDEC" {
                    *v = dec.to_string();
                }
            }
            h.write_frame(&format!("l{i}.fits"), &as_cards(&c));
        }

        h.scan_overridden(ImportOverrides {
            mosaic: true,
            ..Default::default()
        })
        .await
        .unwrap();

        let panels = h.count("SELECT COUNT(*) FROM mosaic_panels").await;
        assert_eq!(panels, 2, "each distinct pointing should get its own panel");

        let is_mosaic: i64 = sqlx::query_scalar("SELECT is_mosaic FROM targets")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(is_mosaic, 1);

        // Both frames placed, neither flagged.
        let flagged = h.count("SELECT COUNT(*) FROM frames WHERE needs_review = 1").await;
        assert_eq!(flagged, 0);
        let unplaced = h
            .count("SELECT COUNT(*) FROM frames WHERE frame_type='light' AND panel_id IS NULL")
            .await;
        assert_eq!(unplaced, 0);
    }

    #[tokio::test]
    async fn without_mosaic_mode_a_second_pointing_is_flagged_not_split() {
        let h = Harness::new().await;
        for (i, ra) in ["'00 42 44.3'", "'00 48 00.0'"].iter().enumerate() {
            let mut c = light(&format!("2026-07-25T22:{i}0:00.000"), "Ha", "300.0");
            for (k, v) in c.iter_mut() {
                if *k == "OBJCTRA" {
                    *v = ra.to_string();
                }
            }
            h.write_frame(&format!("l{i}.fits"), &as_cards(&c));
        }

        h.scan().await.unwrap();

        assert_eq!(h.count("SELECT COUNT(*) FROM mosaic_panels").await, 1);
        assert_eq!(
            h.count("SELECT COUNT(*) FROM frames WHERE needs_review = 1").await,
            1,
            "the off-centre frame should ask rather than split the target"
        );
    }

    #[tokio::test]
    async fn dithering_does_not_create_panels_even_in_mosaic_mode() {
        // A dither is a few arcseconds; the panel tolerance is a fraction of the
        // field of view, so it must stay well inside one panel.
        let h = Harness::new().await;
        for (i, ra) in ["'00 42 44.3'", "'00 42 44.9'", "'00 42 43.7'"].iter().enumerate() {
            let mut c = light(&format!("2026-07-25T22:{i}0:00.000"), "Ha", "300.0");
            for (k, v) in c.iter_mut() {
                if *k == "OBJCTRA" {
                    *v = ra.to_string();
                }
            }
            h.write_frame(&format!("l{i}.fits"), &as_cards(&c));
        }

        h.scan_overridden(ImportOverrides {
            mosaic: true,
            ..Default::default()
        })
        .await
        .unwrap();

        assert_eq!(h.count("SELECT COUNT(*) FROM mosaic_panels").await, 1);
    }

    #[tokio::test]
    async fn panel_numbers_are_read_from_the_object_header() {
        // The KStars mosaic tool writes 'M 31-1', 'M 31-2'. No mosaic flag, no
        // override — the header already says everything needed.
        let h = Harness::new().await;
        for i in 1..=3 {
            let mut c = light(&format!("2026-07-25T22:{i}0:00.000"), "Ha", "300.0");
            for (k, v) in c.iter_mut() {
                if *k == "OBJECT" {
                    *v = format!("'M 31-{i}'");
                }
            }
            h.write_frame(&format!("p{i}.fits"), &as_cards(&c));
        }
        h.scan().await.unwrap();

        // One target, not three bogus ones (M 311, M 312, M 313).
        assert_eq!(h.count("SELECT COUNT(*) FROM targets").await, 1);
        let name: String = sqlx::query_scalar("SELECT name FROM targets")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(name, "M 31");

        let panels: Vec<i64> =
            sqlx::query_scalar("SELECT panel_index FROM mosaic_panels ORDER BY panel_index")
                .fetch_all(&h.state.db.read)
                .await
                .unwrap();
        assert_eq!(panels, vec![1, 2, 3]);

        // Each frame landed on its own panel, none flagged.
        let placed: Vec<i64> = sqlx::query_scalar(
            "SELECT p.panel_index FROM frames f JOIN mosaic_panels p ON p.id = f.panel_id
             ORDER BY p.panel_index",
        )
        .fetch_all(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(placed, vec![1, 2, 3]);
        assert_eq!(
            h.count("SELECT COUNT(*) FROM frames WHERE needs_review = 1").await,
            0
        );
    }

    #[tokio::test]
    async fn the_nina_panel_naming_is_read_too() {
        let h = Harness::new().await;
        for i in 1..=2 {
            let mut c = light(&format!("2026-07-25T22:{i}0:00.000"), "Ha", "300.0");
            for (k, v) in c.iter_mut() {
                if *k == "OBJECT" {
                    *v = format!("'M 31 Panel {i}'");
                }
            }
            h.write_frame(&format!("p{i}.fits"), &as_cards(&c));
        }
        h.scan().await.unwrap();

        assert_eq!(h.count("SELECT COUNT(*) FROM targets").await, 1);
        let labels: Vec<String> =
            sqlx::query_scalar("SELECT label FROM mosaic_panels ORDER BY panel_index")
                .fetch_all(&h.state.db.read)
                .await
                .unwrap();
        assert_eq!(labels, vec!["Panel 1", "Panel 2"]);
    }

    #[tokio::test]
    async fn an_explicit_panel_override_wins_over_the_header() {
        // The per-panel-directory workflow: the folder knows which panel it is
        // even when the header does not, and the user says so on the form.
        let h = Harness::new().await;
        let c = light("2026-07-25T22:00:00.000", "Ha", "300.0");
        h.write_frame("l.fits", &as_cards(&c));

        h.scan_overridden(ImportOverrides {
            panel: Some(7),
            ..Default::default()
        })
        .await
        .unwrap();

        let idx: i64 = sqlx::query_scalar(
            "SELECT p.panel_index FROM frames f JOIN mosaic_panels p ON p.id = f.panel_id",
        )
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(idx, 7);
    }

    #[tokio::test]
    async fn a_panel_in_the_header_survives_a_target_override() {
        // Overriding the target must not throw away the panel the header knew.
        let h = Harness::new().await;
        for i in 1..=2 {
            let mut c = light(&format!("2026-07-25T22:{i}0:00.000"), "Ha", "300.0");
            for (k, v) in c.iter_mut() {
                if *k == "OBJECT" {
                    *v = format!("'Seq-thing Panel {i}'");
                }
            }
            h.write_frame(&format!("p{i}.fits"), &as_cards(&c));
        }

        h.scan_overridden(ImportOverrides {
            target: Some("M 31".into()),
            ..Default::default()
        })
        .await
        .unwrap();

        let name: String = sqlx::query_scalar("SELECT name FROM targets")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(name, "M 31");
        let panels: Vec<i64> =
            sqlx::query_scalar("SELECT panel_index FROM mosaic_panels ORDER BY panel_index")
                .fetch_all(&h.state.db.read)
                .await
                .unwrap();
        assert_eq!(panels, vec![1, 2]);
    }

    #[tokio::test]
    async fn a_target_with_a_hyphenated_catalogue_name_is_not_split_into_panels() {
        // Sh2-240 is one target, not panel 240 of SH2.
        let h = Harness::new().await;
        let mut c = light("2026-07-25T22:00:00.000", "Ha", "300.0");
        for (k, v) in c.iter_mut() {
            if *k == "OBJECT" {
                *v = "'Sh2-240'".to_string();
            }
        }
        h.write_frame("l.fits", &as_cards(&c));
        h.scan().await.unwrap();

        let name: String = sqlx::query_scalar("SELECT name FROM targets")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(name, "Sh2-240");
        let idx: i64 = sqlx::query_scalar("SELECT panel_index FROM mosaic_panels")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(idx, 0, "a single-panel target keeps panel 0");
    }

    // ── Per-panel flats ──────────────────────────────────────────────────────

    /// Two panels of lights, each with its own flat set, all named the way the
    /// KStars mosaic tool names them.
    async fn per_panel_session(h: &Harness) {
        for panel in 1..=2 {
            for i in 0..2 {
                let mut c = light(&format!("2026-07-25T2{panel}:{i}0:00.000"), "Ha", "300.0");
                for (k, v) in c.iter_mut() {
                    if *k == "OBJECT" {
                        *v = format!("'M 31-{panel}'");
                    }
                }
                h.write_frame(&format!("light_{panel}_{i}.fits"), &as_cards(&c));
            }
            let mut f = light(&format!("2026-07-26T0{panel}:00:00.000"), "Ha", "2.0");
            f[0] = ("IMAGETYP", "'Flat Frame'".to_string());
            for (k, v) in f.iter_mut() {
                if *k == "OBJECT" {
                    *v = format!("'M 31-{panel}'");
                }
            }
            h.write_frame(&format!("flat_{panel}.fits"), &as_cards(&f));
        }
    }

    #[tokio::test]
    async fn flats_carry_their_panel_onto_the_calibration_group() {
        let h = Harness::new().await;
        per_panel_session(&h).await;
        h.scan().await.unwrap();

        // One flat group per panel, each tagged with it.
        let rows: Vec<(i64, Option<i64>)> = sqlx::query_as(
            "SELECT id, panel_id FROM calibration_groups WHERE group_type = 'flat'
             ORDER BY id",
        )
        .fetch_all(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(rows.len(), 2, "each panel's flats form their own set");
        assert!(rows.iter().all(|(_, p)| p.is_some()));
        assert_ne!(rows[0].1, rows[1].1);

        // The flat frames themselves stay free of a target or panel: only lights
        // carry those, and a panel is a property of the set.
        let leaked = h
            .count(
                "SELECT COUNT(*) FROM frames
                 WHERE frame_type = 'flat' AND (target_id IS NOT NULL OR panel_id IS NOT NULL)",
            )
            .await;
        assert_eq!(leaked, 0);
    }

    #[tokio::test]
    async fn each_panels_lights_get_their_own_panels_flats() {
        let h = Harness::new().await;
        per_panel_session(&h).await;
        h.scan().await.unwrap();
        crate::matcher::run(&h.state.db, None).await.unwrap();

        // Every light's flat assignment must point at the group tagged with that
        // light's own panel.
        let mismatched = h
            .count(
                "SELECT COUNT(*) FROM frames f
                 JOIN calibration_assignments a
                   ON a.light_frame_id = f.id AND a.role = 'flat'
                 JOIN calibration_groups g ON g.id = a.group_id
                 WHERE f.frame_type = 'light' AND g.panel_id IS NOT f.panel_id",
            )
            .await;
        assert_eq!(mismatched, 0);

        let matched = h
            .count("SELECT COUNT(*) FROM calibration_assignments WHERE role = 'flat'")
            .await;
        assert_eq!(matched, 4, "all four lights should get a flat");
    }

    #[tokio::test]
    async fn a_panel_without_its_own_flats_still_gets_calibrated() {
        // Most people shoot one flat set for a whole mosaic. Panel agreement is a
        // preference, so a panel with no flats of its own borrows a neighbour's
        // rather than going uncalibrated.
        let h = Harness::new().await;
        for panel in 1..=2 {
            let mut c = light(&format!("2026-07-25T2{panel}:00:00.000"), "Ha", "300.0");
            for (k, v) in c.iter_mut() {
                if *k == "OBJECT" {
                    *v = format!("'M 31-{panel}'");
                }
            }
            h.write_frame(&format!("light_{panel}.fits"), &as_cards(&c));
        }
        // Flats for panel 1 only.
        let mut f = light("2026-07-26T01:00:00.000", "Ha", "2.0");
        f[0] = ("IMAGETYP", "'Flat Frame'".to_string());
        for (k, v) in f.iter_mut() {
            if *k == "OBJECT" {
                *v = "'M 31-1'".to_string();
            }
        }
        h.write_frame("flat.fits", &as_cards(&f));

        h.scan().await.unwrap();
        crate::matcher::run(&h.state.db, None).await.unwrap();

        assert_eq!(
            h.count("SELECT COUNT(*) FROM calibration_assignments WHERE role = 'flat'")
                .await,
            2,
            "both panels' lights should get a flat"
        );
    }

    // ── Manual pinning ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn a_flat_rejected_for_age_can_be_pinned_by_hand() {
        // The case that motivates the feature: the optics have not moved, but the
        // flats are older than the automatic age limit.
        let h = Harness::new().await;
        let c = light("2026-08-20T22:00:00.000", "Ha", "300.0");
        h.write_frame("l.fits", &as_cards(&c));
        let mut f = light("2026-07-25T05:00:00.000", "Ha", "2.0"); // ~26 days earlier
        f[0] = ("IMAGETYP", "'Flat Frame'".to_string());
        h.write_frame("f.fits", &as_cards(&f));
        h.scan().await.unwrap();

        let report = crate::matcher::run(&h.state.db, None).await.unwrap();
        assert!(
            report.unmatched.iter().any(|u| u.role == "flat"),
            "the flat should be too old to match automatically"
        );

        let light_id: i64 =
            sqlx::query_scalar("SELECT id FROM frames WHERE frame_type = 'light'")
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        let group_id: i64 =
            sqlx::query_scalar("SELECT id FROM calibration_groups WHERE group_type = 'flat'")
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();

        // The candidate list must show it, with the reason it was turned down.
        let cands = crate::matcher::candidates_for_light(
            &h.state.db,
            light_id,
            astro_core::model::CalibRole::Flat,
        )
        .await
        .unwrap();
        assert_eq!(cands.len(), 1);
        assert!(!cands[0].eligible);
        assert!(
            cands[0].reason.as_deref().unwrap_or("").contains("day limit"),
            "{:?}",
            cands[0].reason
        );

        crate::matcher::assign_manual(
            &h.state.db,
            astro_core::model::CalibRole::Flat,
            None,
            Some(group_id),
            &[light_id],
        )
        .await
        .unwrap();

        let (gid, pinned): (i64, i64) = sqlx::query_as(
            "SELECT group_id, is_pinned FROM calibration_assignments WHERE role = 'flat'",
        )
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(gid, group_id);
        assert_eq!(pinned, 1);

        // And it survives the automatic matcher running again.
        crate::matcher::run(&h.state.db, None).await.unwrap();
        let still: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM calibration_assignments WHERE role='flat' AND is_pinned=1",
        )
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(still, 1);
    }

    #[tokio::test]
    async fn unpinning_hands_the_choice_back_to_the_matcher() {
        let h = Harness::new().await;
        let c = light("2026-07-25T22:00:00.000", "Ha", "300.0");
        h.write_frame("l.fits", &as_cards(&c));
        let mut f = light("2026-07-26T05:00:00.000", "Ha", "2.0");
        f[0] = ("IMAGETYP", "'Flat Frame'".to_string());
        h.write_frame("f.fits", &as_cards(&f));
        h.scan().await.unwrap();

        let light_id: i64 =
            sqlx::query_scalar("SELECT id FROM frames WHERE frame_type = 'light'")
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        let group_id: i64 =
            sqlx::query_scalar("SELECT id FROM calibration_groups WHERE group_type = 'flat'")
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();

        crate::matcher::assign_manual(
            &h.state.db,
            astro_core::model::CalibRole::Flat,
            None,
            Some(group_id),
            &[light_id],
        )
        .await
        .unwrap();
        let cleared = crate::matcher::unpin(
            &h.state.db,
            astro_core::model::CalibRole::Flat,
            &[light_id],
        )
        .await
        .unwrap();
        assert_eq!(cleared, 1);

        // Automatic matching fills it back in, unpinned.
        crate::matcher::run(&h.state.db, None).await.unwrap();
        let (n, pinned): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(MAX(is_pinned), 0)
             FROM calibration_assignments WHERE role = 'flat'",
        )
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!((n, pinned), (1, 0));
    }

    #[tokio::test]
    async fn a_selector_with_no_criteria_is_refused() {
        // An empty selector would pin one flat set across the entire library.
        let h = Harness::new().await;
        let err = crate::matcher::LightSelector::default()
            .resolve(&h.state.db.read)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("refusing"), "{err}");
    }

    #[tokio::test]
    async fn a_selector_can_scope_an_assignment_to_a_whole_class() {
        // Pinning one frame at a time across 300 subs would be unusable.
        let h = Harness::new().await;
        for i in 0..4 {
            let c = light(&format!("2026-07-25T22:{i}0:00.000"), "Ha", "300.0");
            h.write_frame(&format!("l{i}.fits"), &as_cards(&c));
        }
        h.scan().await.unwrap();

        let target_id: i64 = sqlx::query_scalar("SELECT id FROM targets")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        let ids = crate::matcher::LightSelector {
            target_id: Some(target_id),
            ..Default::default()
        }
        .resolve(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(ids.len(), 4);
    }

    #[tokio::test]
    async fn overrides_are_recorded_on_the_job() {
        // The import history should explain why frames were filed as they were.
        let h = Harness::new().await;
        let c = light("2026-07-25T22:00:00.000", "Ha", "300.0");
        h.write_frame("l.fits", &as_cards(&c));

        let job = h
            .scan_overridden(ImportOverrides {
                target: Some("M 31".into()),
                night_of: Some("2026-07-25".into()),
                mosaic: true,
                panel: None,
            })
            .await
            .unwrap();

        let row = sqlx::query(
            "SELECT override_target, override_night_of, override_mosaic, override_panel
             FROM ingest_jobs WHERE id = ?",
        )
        .bind(job)
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(row.get::<Option<String>, _>(0).as_deref(), Some("M 31"));
        assert_eq!(row.get::<Option<String>, _>(1).as_deref(), Some("2026-07-25"));
        assert_eq!(row.get::<i64, _>(2), 1);
    }

    #[tokio::test]
    async fn a_restored_backup_relinks_rather_than_reporting_a_useless_duplicate() {
        // Hash is known, but the managed file is gone: put it back.
        let h = Harness::new().await;
        let c = light("2026-07-25T22:00:00.000", "Ha", "300.0");
        h.write_frame("l.fits", &as_cards(&c));
        h.scan().await.unwrap();

        let path: String = sqlx::query_scalar("SELECT path FROM frames")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        std::fs::remove_file(h.state.config.library_root.join(&path)).unwrap();

        let job = h.scan().await.unwrap();
        let p = h.progress(job).await;
        assert_eq!(p.imported, 1, "the missing file should be restored");
        assert_eq!(p.duplicates, 0);
        assert!(h.state.config.library_root.join(&path).exists());
        assert_eq!(h.count("SELECT COUNT(*) FROM frames").await, 1);
    }
}
