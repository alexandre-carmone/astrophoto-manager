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
use crate::{identify, resolve, solver};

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
    /// Files every frame in the job — lights *and* calibration — into this
    /// session, whatever their headers say the date is.
    ///
    /// This is the point of the session-first flow. A set of flats belongs to
    /// the run you shot it for, and you know which run that is; deriving it from
    /// `DATE-OBS` is a guess that goes wrong the moment you shoot flats the next
    /// morning, or reuse a session across a weekend.
    pub session_id: Option<i64>,
    /// Commit frames that disagree with the target session about the night or
    /// the optical train, instead of holding them for confirmation.
    #[serde(default)]
    pub confirm_mismatch: bool,
    /// Declares what every file in this import is: lights, darks, flats, bias or
    /// dark-flats.
    ///
    /// The escape hatch for the one classification failure that used to have no
    /// answer. `IMAGETYP` is usually present and usually understood, but a DSLR
    /// conversion or a script's output frequently carries none, and the
    /// directory-name fallback only fires when the directory happens to be named
    /// after a frame type. Without this the file was *skipped* — the pipeline
    /// refusing to guess, with no way for the user to say what they had plainly
    /// just selected.
    ///
    /// It wins outright, including over a header we would otherwise refuse: this
    /// is a per-job assertion someone typed about files they chose, and "these
    /// are darks" has to mean these are darks or it is not worth having. The
    /// protection against importing focus runs and alignment exposures still
    /// applies to every import that leaves this unset, which is all of them by
    /// default.
    pub frame_type: Option<FrameType>,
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
            "SELECT override_target, override_night_of, override_mosaic, override_panel,
                    override_session, confirm_mismatch, override_frame_type
             FROM ingest_jobs WHERE id = ?",
        )
        .bind(job_id)
        .fetch_optional(pool)
        .await;
        let overrides = match row {
            Ok(Some(r)) => ImportOverrides {
                target: r.get(0),
                night_of: r.get(1),
                mosaic: r.get::<i64, _>(2) == 1,
                panel: r.get(3),
                session_id: r.get(4),
                confirm_mismatch: r.get::<i64, _>(5) == 1,
                // Round-trips through the same enum that wrote it, so a value
                // the CHECK constraint would not admit cannot come back out.
                frame_type: r.get::<Option<String>, _>(6).and_then(|v| v.parse().ok()),
            },
            _ => ImportOverrides::default(),
        };
        tracing::info!(job_id, ?overrides, "import overrides for this job");
        overrides
    }
}

/// A progress snapshot, pushed to the UI over SSE and returned by the polling
/// endpoint.
///
/// # One bus, four kinds of job
///
/// Scans, uploads, stacks and calibrations all publish here. They share the
/// counter columns because their shapes really are the same — a total, a
/// running count, and buckets for what happened to each unit — but the units
/// differ, so the UI labels them from `kind`:
///
/// | field        | scan / upload    | stack                     | calibrate               |
/// |--------------|------------------|---------------------------|-------------------------|
/// | `total`      | files found      | groups to stack           | lights to calibrate     |
/// | `processed`  | files done       | groups finished           | lights finished         |
/// | `imported`   | frames added     | masters written           | outputs written         |
/// | `duplicates` | already present  | identical master existed  | already calibrated      |
/// | `skipped`    | not FITS/refused | too few frames            | no master assigned      |
/// | `failed`     | errors           | errors                    | errors                  |
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobProgress {
    pub job_id: i64,
    /// `scan` | `upload` | `stack` | `calibrate`.
    pub kind: String,
    pub state: String,
    pub total: i64,
    pub processed: i64,
    pub imported: i64,
    pub duplicates: i64,
    pub skipped: i64,
    pub failed: i64,
    /// Parsed but not imported, waiting on the user to confirm they really do
    /// belong in this session.
    pub held: i64,
    /// The distinct reasons behind `held`, with how many files each covers, so
    /// the confirmation dialog can say what the disagreement actually is rather
    /// than only how many files it affects.
    pub mismatches: Vec<Mismatch>,
    /// Imported, but with something worth saying out loud — a frame from another
    /// night than the session's. Counted separately from `imported` only for
    /// display; these frames are in the library like any other.
    pub warnings: i64,
    /// The distinct reasons behind `warnings`, in the same shape as `mismatches`.
    pub notices: Vec<Mismatch>,
    pub current_path: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mismatch {
    pub reason: String,
    pub count: i64,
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
    ///
    /// Note this queue has a **single sequential consumer**. It is the right
    /// place for a second of work per frame and the wrong place for a stack,
    /// which would stall every thumbnail behind it for minutes; stack and
    /// calibrate jobs spawn their own task and take a CPU permit instead.
    pub fn defer(&self, frame_id: i64) {
        let _ = self.deferred.send(frame_id);
    }

    /// Register a job's cancellation token, so `DELETE /api/ingest/:id` reaches
    /// it. Extracted from [`start_scan`] because stack and calibrate jobs want
    /// exactly the same lifecycle.
    pub fn register(&self, job_id: i64) -> CancellationToken {
        let token = CancellationToken::new();
        self.cancels.lock().unwrap().insert(job_id, token.clone());
        token
    }

    pub fn unregister(&self, job_id: i64) {
        self.cancels.lock().unwrap().remove(&job_id);
    }

    /// A CPU permit, held across a `spawn_blocking` pixel stage so that pixel
    /// work from every source shares one budget.
    pub async fn cpu_permit(&self) -> tokio::sync::OwnedSemaphorePermit {
        self.cpu
            .clone()
            .acquire_owned()
            .await
            .expect("the CPU semaphore is never closed")
    }

    /// Push a snapshot onto the shared bus. A send error only means nobody is
    /// watching.
    pub fn publish_snapshot(&self, progress: JobProgress) {
        let _ = self.progress.send(progress);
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
             override_target, override_night_of, override_mosaic, override_panel,
             override_session, confirm_mismatch, override_frame_type)
         VALUES ('scan', ?, ?, 'queued', ?, ?, ?, ?, ?, ?, ?) RETURNING id",
    )
    .bind(root.to_string_lossy().to_string())
    .bind(delete_source as i64)
    .bind(&overrides.target)
    .bind(&overrides.night_of)
    .bind(overrides.mosaic as i64)
    .bind(overrides.panel)
    .bind(overrides.session_id)
    .bind(overrides.confirm_mismatch as i64)
    .bind(overrides.frame_type.map(|t| t.as_str()))
    .fetch_one(&state.db.write)
    .await?;
    let job_id: i64 = row.get(0);

    let token = state.ingest.register(job_id);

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
        state.ingest.unregister(job_id);
    });

    Ok(job_id)
}

/// Create an upload job. Files arrive one at a time via [`ingest_uploaded_file`].
pub async fn start_upload_job(state: &AppState, overrides: ImportOverrides) -> Result<i64> {
    overrides.validate()?;
    let row = sqlx::query(
        "INSERT INTO ingest_jobs
            (kind, delete_source, state, started_at,
             override_target, override_night_of, override_mosaic, override_panel,
             override_session, confirm_mismatch, override_frame_type)
         VALUES ('upload', 1, 'running', strftime('%Y-%m-%dT%H:%M:%fZ','now'),
                 ?, ?, ?, ?, ?, ?, ?)
         RETURNING id",
    )
    .bind(&overrides.target)
    .bind(&overrides.night_of)
    .bind(overrides.mosaic as i64)
    .bind(overrides.panel)
    .bind(overrides.session_id)
    .bind(overrides.confirm_mismatch as i64)
    .bind(overrides.frame_type.map(|t| t.as_str()))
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

    // A held upload has to keep its bytes: confirming must not mean asking the
    // browser to send a 50 MB file a second time. The staged copy is moved
    // somewhere the caller will not clean up, and the item points at it.
    let recorded = match &outcome {
        Ok(ItemOutcome::Held { .. }) => {
            let dir = state.config.held_dir(job_id);
            tokio::fs::create_dir_all(&dir).await?;
            let name = staged.file_name().unwrap_or_else(|| "held.fits".as_ref());
            let kept = dir.join(name);
            tokio::fs::rename(staged, &kept).await?;
            kept
        }
        _ => staged.to_path_buf(),
    };

    record_outcome(state, job_id, &recorded, &outcome).await?;
    publish(&state.clone(), job_id).await.ok();
    outcome
}

pub async fn finish_upload_job(state: &AppState, job_id: i64) -> Result<()> {
    finish_job(state, job_id, "done").await
}

/// Close a job, downgrading `done` to `needs_confirmation` when something is
/// still waiting on the user.
///
/// A job that held frames is not finished — it is paused mid-question — and
/// saying "done" while files sit unimported would be a lie the UI then has to
/// work around.
async fn finish_job(state: &AppState, job_id: i64, state_if_clean: &str) -> Result<()> {
    let held: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM ingest_items WHERE job_id = ? AND state = 'held'")
            .bind(job_id)
            .fetch_one(&state.db.read)
            .await?;
    let final_state = if held > 0 {
        "needs_confirmation"
    } else {
        state_if_clean
    };
    // Everything the job still owes is settled *before* it says it is finished.
    // A watcher that sees a terminal state and immediately reads the session
    // must not catch it half-updated.
    backfill_session_night(state, job_id).await?;
    sqlx::query(
        "UPDATE ingest_jobs SET state = ?,
            finished_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?",
    )
    .bind(final_state)
    .bind(job_id)
    .execute(&state.db.write)
    .await?;
    publish(state, job_id).await.ok();
    Ok(())
}

/// Give an undated session the date its frames imply.
///
/// This is the other half of "create a session with no information": you make an
/// empty session, drop a night's files into it, and it knows when it was. Only
/// ever fills a blank — a date you typed is never overwritten by one guessed
/// from a header.
async fn backfill_session_night(state: &AppState, job_id: i64) -> Result<()> {
    let Some(session_id): Option<i64> =
        sqlx::query_scalar("SELECT override_session FROM ingest_jobs WHERE id = ?")
            .bind(job_id)
            .fetch_optional(&state.db.read)
            .await?
            .flatten()
    else {
        return Ok(());
    };

    // The date the frames imply is their *night* — local date of (observation −
    // 12h) — not the UTC date printed on the earliest DATE-OBS. Storing the
    // latter would make the session disagree with every frame of a night shot
    // after midnight UTC, and since this value is then compared against each new
    // frame's night, the whole rest of the session would be held. `night_of` is
    // monotonic in the timestamp, so the earliest frame carries the earliest
    // night.
    let earliest: Option<String> = sqlx::query_scalar(
        "SELECT MIN(date_obs_utc) FROM frames
         WHERE session_id = ? AND deleted_at IS NULL",
    )
    .bind(session_id)
    .fetch_optional(&state.db.read)
    .await?
    .flatten();

    let Some(observed) = earliest.and_then(|d| d.parse::<DateTime<Utc>>().ok()) else {
        return Ok(());
    };
    let tz = session_timezone(state, session_id).await;

    sqlx::query(
        "UPDATE sessions SET night_of = ?
         WHERE id = ? AND (night_of IS NULL OR trim(night_of) = '')",
    )
    .bind(resolve::night_of(observed, &tz))
    .bind(session_id)
    .execute(&state.db.write)
    .await?;
    Ok(())
}

/// The timezone a session's nights are reckoned in: its own site's, or the
/// default site's when the session was created without one.
async fn session_timezone(state: &AppState, session_id: i64) -> String {
    let site_id: Option<i64> = sqlx::query_scalar("SELECT site_id FROM sessions WHERE id = ?")
        .bind(session_id)
        .fetch_optional(&state.db.read)
        .await
        .ok()
        .flatten()
        .flatten();
    let site_id = match site_id {
        Some(id) => id,
        None => state.db.setting("default_site_id", 1i64).await,
    };
    resolve::site_timezone(&state.db.read, site_id).await
}

// ── Confirming what was held ─────────────────────────────────────────────────

/// Re-run every held item in a job, this time accepting the mismatch.
///
/// The held item's `source_path` is deliberately a file that still exists — the
/// user's own for a scan, the retained staging copy for an upload — so this
/// never needs the bytes sent again.
pub async fn confirm_held(state: &AppState, job_id: i64) -> Result<i64> {
    let job = sqlx::query("SELECT kind, delete_source FROM ingest_jobs WHERE id = ?")
        .bind(job_id)
        .fetch_optional(&state.db.read)
        .await?
        .context("no such job")?;
    let kind: String = job.get(0);
    // An upload's held copy is ours, so consuming it is right; a scan's is the
    // user's original and obeys the job's own setting.
    let delete_source = kind == "upload" || job.get::<i64, _>(1) == 1;

    let held: Vec<String> = sqlx::query_scalar(
        "SELECT source_path FROM ingest_items WHERE job_id = ? AND state = 'held'",
    )
    .bind(job_id)
    .fetch_all(&state.db.read)
    .await?;
    if held.is_empty() {
        return Ok(0);
    }

    // These items were already counted once when they were held. Undo that so
    // re-recording them below does not double the totals.
    sqlx::query("UPDATE ingest_jobs SET processed = processed - ?, held = held - ? WHERE id = ?")
        .bind(held.len() as i64)
        .bind(held.len() as i64)
        .bind(job_id)
        .execute(&state.db.write)
        .await?;

    let mut overrides = ImportOverrides::load(&state.db.read, job_id).await;
    overrides.confirm_mismatch = true;

    let mut imported = 0i64;
    for source in &held {
        let path = PathBuf::from(source);
        let outcome = process_file(state, job_id, &path, None, delete_source, &overrides).await;
        if matches!(outcome, Ok(ItemOutcome::Imported { .. })) {
            imported += 1;
        }
        record_outcome(state, job_id, &path, &outcome).await?;
    }

    sqlx::query("UPDATE ingest_jobs SET confirm_mismatch = 1 WHERE id = ?")
        .bind(job_id)
        .execute(&state.db.write)
        .await?;
    let _ = tokio::fs::remove_dir_all(state.config.held_dir(job_id)).await;
    finish_job(state, job_id, "done").await?;
    Ok(imported)
}

/// Drop everything a job held, and the staged copies behind it.
pub async fn discard_held(state: &AppState, job_id: i64) -> Result<i64> {
    let held: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM ingest_items WHERE job_id = ? AND state = 'held'")
            .bind(job_id)
            .fetch_one(&state.db.read)
            .await?;

    sqlx::query(
        "UPDATE ingest_items SET state = 'skipped',
             error = 'not added: ' || COALESCE(error, 'did not match the session'),
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE job_id = ? AND state = 'held'",
    )
    .bind(job_id)
    .execute(&state.db.write)
    .await?;
    sqlx::query("UPDATE ingest_jobs SET held = 0, skipped = skipped + ? WHERE id = ?")
        .bind(held)
        .bind(job_id)
        .execute(&state.db.write)
        .await?;

    let _ = tokio::fs::remove_dir_all(state.config.held_dir(job_id)).await;
    finish_job(state, job_id, "done").await?;
    Ok(held)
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

    finish_job(&state, job_id, "done").await?;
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
    Imported {
        frame_id: i64,
        /// Something the user should know about a frame that was nonetheless
        /// imported — currently only "this is from another night than the
        /// session you put it in".
        warning: Option<String>,
    },
    Duplicate {
        frame_id: i64,
    },
    /// Deliberately not imported: a focus frame, an alignment exposure, a
    /// tile-compressed file we cannot read.
    Skipped {
        reason: String,
    },
    /// Parsed and resolved, but it disagrees with the session it was aimed at
    /// about the night or the optical train. Nothing has been written and the
    /// file is still where it was; the user is being asked first.
    Held {
        reason: String,
    },
    Failed {
        stage: &'static str,
        error: String,
    },
}

impl ItemOutcome {
    fn state(&self) -> &'static str {
        match self {
            ItemOutcome::Imported { .. } => "committed",
            ItemOutcome::Duplicate { .. } => "duplicate",
            ItemOutcome::Skipped { .. } => "skipped",
            ItemOutcome::Held { .. } => "held",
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
            ItemOutcome::Imported { frame_id, warning } => {
                (o.state(), Some(*frame_id), None, warning.clone())
            }
            ItemOutcome::Duplicate { frame_id } => (o.state(), Some(*frame_id), None, None),
            ItemOutcome::Skipped { reason } | ItemOutcome::Held { reason } => {
                (o.state(), None, None, Some(reason.clone()))
            }
            ItemOutcome::Failed { stage, error } => {
                (o.state(), None, Some(*stage), Some(error.clone()))
            }
        },
        Err(e) => ("failed", None, Some("unknown"), Some(e.to_string())),
    };

    tracing::info!(
        job_id,
        path = %source.display(),
        outcome = item_state,
        frame_id = ?frame_id,
        detail = error.as_deref().unwrap_or(""),
        "ingest item settled"
    );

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
        "held" => "held",
        _ => "failed",
    };
    // A warned import counts in both: it is an import like any other, and the
    // warning is a second, independent thing to report.
    let warned = matches!(
        outcome,
        Ok(ItemOutcome::Imported {
            warning: Some(_),
            ..
        })
    );
    let also_warning = if warned {
        ", warnings = warnings + 1"
    } else {
        ""
    };
    sqlx::query(&format!(
        "UPDATE ingest_jobs SET processed = processed + 1, {column} = {column} + 1{also_warning}
         WHERE id = ?"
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
        "SELECT state, total, processed, imported, duplicates, skipped, failed, error, held, kind,
                warnings
         FROM ingest_jobs WHERE id = ?",
    )
    .bind(job_id)
    .fetch_one(&state.db.read)
    .await?;
    let held: i64 = r.get(8);
    let warnings: i64 = r.get(10);

    // Only worth a query when something is actually waiting.
    let mismatches = if held > 0 {
        sqlx::query(
            "SELECT COALESCE(error, 'does not match the session') AS reason, COUNT(*) AS n
             FROM ingest_items WHERE job_id = ? AND state = 'held'
             GROUP BY reason ORDER BY n DESC",
        )
        .bind(job_id)
        .fetch_all(&state.db.read)
        .await?
        .iter()
        .map(|r| Mismatch {
            reason: r.get(0),
            count: r.get(1),
        })
        .collect()
    } else {
        Vec::new()
    };

    // Same shape, same reason: the reasons are worth more than the count, and
    // several files usually share one.
    let notices = if warnings > 0 {
        sqlx::query(
            "SELECT error AS reason, COUNT(*) AS n
             FROM ingest_items
             WHERE job_id = ? AND state = 'committed' AND error IS NOT NULL
             GROUP BY reason ORDER BY n DESC",
        )
        .bind(job_id)
        .fetch_all(&state.db.read)
        .await?
        .iter()
        .map(|r| Mismatch {
            reason: r.get(0),
            count: r.get(1),
        })
        .collect()
    } else {
        Vec::new()
    };

    Ok(JobProgress {
        job_id,
        kind: r.get(9),
        state: r.get(0),
        total: r.get(1),
        processed: r.get(2),
        imported: r.get(3),
        duplicates: r.get(4),
        skipped: r.get(5),
        failed: r.get(6),
        held,
        mismatches,
        warnings,
        notices,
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
    if let Some(row) =
        sqlx::query("SELECT id, path, materialized, deleted_at FROM frames WHERE content_hash = ?")
            .bind(&hash)
            .fetch_optional(&state.db.read)
            .await?
    {
        let frame_id: i64 = row.get(0);
        let path: String = row.get(1);
        let materialized: i64 = row.get(2);
        let trashed: Option<String> = row.get(3);

        // Re-importing a file you deleted is how most people would try to undo
        // deleting it, so let it mean that. The frame comes back rather than
        // being reported as a duplicate of something the library will not admit
        // it still has.
        if trashed.is_some() {
            crate::trash::restore(state, &[frame_id]).await?;
            tracing::info!(frame_id, "re-import restored a frame from the trash");
            return Ok(ItemOutcome::Imported {
                frame_id,
                warning: None,
            });
        }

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
            return Ok(ItemOutcome::Imported {
                frame_id,
                warning: None,
            });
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

    // An asserted type answers both of the next two questions at once, so it is
    // consulted before either is asked. See `ImportOverrides::frame_type` for
    // why it also overrides a refusal: the alternative is telling someone their
    // hand-picked darks are unimportable because a script wrote `IMAGETYP =
    // 'FOCUS'` into them.
    let frame_type = match overrides.frame_type {
        Some(asserted) => asserted,
        None => {
            if let Some(reason) = meta.skip_reason {
                return Ok(ItemOutcome::Skipped {
                    reason: reason.to_string(),
                });
            }
            let Some(from_header) = meta.frame_type else {
                return Ok(ItemOutcome::Skipped {
                    reason: "could not determine whether this is a light, dark, flat or bias — \
                             say which on the import form and try again"
                        .into(),
                });
            };
            from_header
        }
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

    // ── does this belong in the session it was aimed at? ─────────────────────
    // Checked after resolution because that is when the night and the train are
    // known, and before anything is written because a held item must leave the
    // file exactly where it was. A night that disagrees is carried forward as a
    // warning instead: the import goes ahead and says so afterwards.
    tracing::info!(
        path = %source.display(),
        aimed_at_session = ?overrides.session_id,
        confirm_mismatch = overrides.confirm_mismatch,
        resolved_session = resolved.session_id,
        frame_night = %resolved.derived_night,
        date_obs = %date_obs,
        "checking whether the frame belongs in the session it was aimed at"
    );
    let mut warning = None;
    if let Some(session_id) = overrides.session_id {
        match session_mismatch(state, session_id, &resolved).await? {
            Some(Disagreement::Night(reason)) => {
                tracing::info!(path = %source.display(), session_id, %reason, "frame imported with a warning");
                warning = Some(reason);
            }
            // Confirming a job is what turns its held frames into imported ones,
            // so the question is only ever asked once.
            Some(Disagreement::Train(reason)) if !overrides.confirm_mismatch => {
                tracing::info!(path = %source.display(), session_id, %reason, "frame held");
                return Ok(ItemOutcome::Held { reason });
            }
            _ => {}
        }
    }

    let file_size = std::fs::metadata(source)
        .map(|m| m.len() as i64)
        .unwrap_or(0);
    let parts = PathParts {
        frame_type,
        target: resolved.target_name.clone(),
        panel_index: resolved.panel_index,
        session_id: Some(resolved.session_id),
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
    let placed = tokio::task::spawn_blocking(move || {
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
    Ok(ItemOutcome::Imported { frame_id, warning })
}

/// How a frame disagrees with the session it was aimed at.
///
/// The two disagreements are answered differently on purpose. A stray night is
/// something people do deliberately and often — a session spanning a weekend,
/// dawn flats filed with the night before — and it changes nothing about how the
/// frame is stored, so it is imported and merely reported. A stray optical train
/// usually means the wrong session was picked, and it decides which calibration
/// masters the frame will be matched with, so that one is still worth stopping
/// for.
enum Disagreement {
    /// Imported anyway, with the reason attached to the item.
    Night(String),
    /// Held, pending the user's confirmation.
    Train(String),
}

/// Why this frame does not look like it belongs in this session, if it does not.
///
/// An empty session never disagrees with anything: the first frames added are
/// what define it.
async fn session_mismatch(
    state: &AppState,
    session_id: i64,
    resolved: &Resolved,
) -> Result<Option<Disagreement>> {
    let db = &state.db;

    // What the session considers its night: what you typed, or failing that what
    // the frames already in it say.
    //
    // The frames' answer is their *night*, not the UTC date of their DATE-OBS:
    // the two differ for anything shot after midnight UTC, and comparing one
    // against the other would hold every frame of a session whose first import
    // happened to land past midnight. `night_of` is monotonic in the timestamp,
    // so the earliest frame's night is the earliest night.
    let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT s.night_of,
                (SELECT MIN(f.date_obs_utc) FROM frames f
                 WHERE f.session_id = s.id AND f.deleted_at IS NULL)
         FROM sessions s WHERE s.id = ?",
    )
    .bind(session_id)
    .fetch_optional(&db.read)
    .await?;

    // A session whose date box was left empty can arrive here as `Some("")`.
    // That is an absent night, not a night no frame can match, and treating it
    // as stated would hold every frame ever aimed at the session.
    let row = row.map(|(stated, earliest): (Option<String>, Option<String>)| {
        (
            stated.filter(|s| !s.trim().is_empty()),
            earliest.filter(|s| !s.trim().is_empty()),
        )
    });
    let (stated_night, earliest_frame) = row.clone().unwrap_or((None, None));

    let night = match row {
        Some((Some(stated), _)) => Some(stated),
        Some((None, Some(earliest))) => match earliest.parse::<DateTime<Utc>>() {
            // Reckoned in the session's timezone, the same one
            // `backfill_session_night` will freeze into `night_of` later, so a
            // session cannot start disagreeing with itself once the date lands.
            Ok(observed) => Some(resolve::night_of(
                observed,
                &session_timezone(state, session_id).await,
            )),
            Err(_) => None,
        },
        _ => None,
    };

    // Everything the night decision rests on, in one line: which of the two
    // sources answered, what each said, and what the frame itself claims. A held
    // first frame is almost always one of these being unexpectedly non-NULL.
    tracing::info!(
        session_id,
        stated_night = stated_night.as_deref().unwrap_or("<none>"),
        earliest_frame = earliest_frame.as_deref().unwrap_or("<none>"),
        session_night = night.as_deref().unwrap_or("<unknown>"),
        frame_night = %resolved.derived_night,
        "session night check"
    );

    if let Some(night) = night {
        if night != resolved.derived_night {
            return Ok(Some(Disagreement::Night(format!(
                "this frame is from the night of {}, the session is {night}",
                resolved.derived_night
            ))));
        }
    }

    // Darks and bias carry no train at all, so they can never disagree about one.
    if let Some(train_id) = resolved.train_id {
        let known: Vec<i64> = sqlx::query_scalar(
            "SELECT DISTINCT optical_train_id FROM frames
             WHERE session_id = ? AND deleted_at IS NULL AND optical_train_id IS NOT NULL",
        )
        .bind(session_id)
        .fetch_all(&db.read)
        .await?;

        tracing::info!(
            session_id,
            frame_train = train_id,
            session_trains = ?known,
            "session train check"
        );

        if !known.is_empty() && !known.contains(&train_id) {
            let existing: Vec<String> = sqlx::query_scalar(
                "SELECT name FROM optical_trains WHERE id IN
                   (SELECT DISTINCT optical_train_id FROM frames
                    WHERE session_id = ? AND deleted_at IS NULL AND optical_train_id IS NOT NULL)
                 ORDER BY name",
            )
            .bind(session_id)
            .fetch_all(&db.read)
            .await?;
            return Ok(Some(Disagreement::Train(format!(
                "this frame was shot through {}, the session uses {}",
                resolved.train_name.as_deref().unwrap_or("another train"),
                existing.join(", ")
            ))));
        }
    }

    Ok(None)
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
    /// The night this frame's own `DATE-OBS` puts it in, before any override.
    /// Only used to notice that a frame disagrees with the session it is being
    /// added to.
    derived_night: String,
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
    // The night this frame would be filed under on its own evidence. Kept even
    // when a session is named explicitly, because it is what the mismatch check
    // compares against.
    let derived_night = resolve::night_of(observed, &tz);
    // An explicit date is the user asserting which night these frames belong to.
    // It overrides the noon-boundary rule rather than feeding into it.
    let night_of = overrides.night_of.clone().unwrap_or(derived_night.clone());

    // A named session wins outright: no date is consulted, guessed or compared.
    // Nothing downstream needs the session's night either — the path is built
    // from the session id — so this is only ever "which session", never "which
    // date does that session imply".
    let session_id = match overrides.session_id {
        Some(id) => {
            resolve::touch_session(db, id, date_obs).await?;
            id
        }
        None => resolve::get_or_create_session(db, &night_of, site_id, date_obs).await?,
    };

    // Plate scale: prefer what a plate solve measured over what the header
    // claims the focal length is, because FOCALLEN is typically the nominal
    // value with any reducer ignored.
    let pixel_size = meta.pixel_size_um.or(camera.pixel_size_um);
    let pixel_scale_asec =
        meta.wcs_scale_asec
            .or_else(|| match (pixel_size, meta.focal_length_mm) {
                (Some(px), Some(fl)) => {
                    astro_core::model::angle::pixel_scale_asec(px, meta.bin_x, fl)
                }
                _ => None,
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
    // Likewise for the type: a frame imported *because* the user said what it is
    // should not then sit in the review queue asking what it is.
    if overrides.frame_type.is_some() {
        confidence = (confidence + meta.type_penalty).min(1.0);
    }
    let mut needs_review = confidence < FrameMeta::REVIEW_THRESHOLD;

    // Flats resolve a panel too, when their name carries one — people who shoot
    // per-panel flats want them matched per panel. The panel is recorded on the
    // calibration *group* rather than the frame row, so only lights ever carry a
    // target or panel of their own.
    let (target_id, target_name, panel_id, panel_index) =
        if matches!(frame_type, FrameType::Light | FrameType::Flat) {
            resolve_target(
                state,
                meta,
                fov_w_deg,
                fov_h_deg,
                overrides,
                &mut needs_review,
            )
            .await?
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
        derived_night,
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

    // No usable name leaves the frame unclassified on purpose, even when it
    // carries a plate solve. Where the telescope pointed is not the same fact as
    // what the picture is of: a field holds several catalogued objects, and a
    // reframing looks exactly like a different target. `identify::refresh` turns
    // the pointing into a *suggestion* once the frame has an id, and the user
    // accepts it — see `identify` for why that boundary is where it is.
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

    Ok((
        Some(target_id),
        Some(name),
        Some(panel_id),
        Some(panel_index),
    ))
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
/// **Every group is session-scoped**, whatever its type. This used to be where
/// the cooled/uncooled dark rule was encoded structurally — an uncooled dark
/// group carried a `session_id` while a cooled one and every bias group were
/// created with NULL, so frames from many nights accumulated into one reusable
/// library entry. Migration `0011` ended that: calibration belongs to the session
/// it was shot in, and a night that wants last month's master dark copies it in
/// rather than sharing the set. So the group key carries the session for all four
/// types, and cross-session reuse is impossible by construction for all of them —
/// which is the same argument that only applied to uncooled darks before.
///
/// A `NULL` here would silently recreate the old shared behaviour, so the column
/// stays nullable only for the pre-migration rows and for `ON DELETE SET NULL`;
/// nothing in this pipeline writes one.
async fn upsert_calibration_group(
    tx: &mut sqlx::SqliteConnection,
    meta: &FrameMeta,
    frame_type: FrameType,
    r: &Resolved,
    date_obs: &str,
) -> Result<i64> {
    debug_assert!(
        frame_type != FrameType::Light,
        "lights do not form calibration groups"
    );
    let session_id = Some(r.session_id);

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
    let exposure = (frame_type != FrameType::Bias).then(|| meta.exposure_s.unwrap_or(0.0));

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

// ── Deferred work: plate solving, thumbnails, quality stats, identification ──

/// Everything a frame needs after its row is committed, in one pass.
///
/// The three CPU-bound stages share a single permit, held for the whole frame.
/// Plate solving is a subprocess; running it outside the semaphore would let one
/// import spawn as many solvers as it has files and make the machine unusable —
/// which is the exact thing the semaphore exists to prevent.
///
/// Each stage is gated on its own state column, so re-queueing a frame to solve
/// it does not also redo thirty seconds of star detection.
async fn process_deferred(state: &AppState, frame_id: i64) -> Result<()> {
    let row = sqlx::query(
        "SELECT f.path, f.content_hash, f.frame_type, f.bayer_pattern, f.row_order,
                f.pixel_scale_asec, c.full_well_adu, f.thumb_state, f.stats_state,
                f.solve_state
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
    let thumb_state: String = row.get(7);
    let stats_state: String = row.get(8);
    let solve_state: String = row.get(9);
    let full_well: Option<f64> = row.get(6);

    let absolute = state.config.library_root.join(&path);
    let is_light = frame_type == "light";

    let _permit = state.ingest.cpu.acquire().await?;

    // 1. Plate solve, if this frame still wants one. Records its own state, and
    //    may replace the frame's coordinates — so read the plate scale after.
    if solve_state == "pending" {
        if let Err(e) = solver::maybe_solve(state, frame_id).await {
            tracing::warn!(frame = frame_id, error = %e, "plate solving failed");
            sqlx::query("UPDATE frames SET solve_state = 'failed' WHERE id = ?")
                .bind(frame_id)
                .execute(&state.db.write)
                .await?;
        }
    }

    // A solve refines the plate scale, and FWHM in arcseconds is derived from it.
    let pixel_scale: Option<f64> = sqlx::query("SELECT pixel_scale_asec FROM frames WHERE id = ?")
        .bind(frame_id)
        .fetch_one(&state.db.read)
        .await?
        .get(0);

    // 2. Thumbnail and star measurements, unless both are already done.
    let measure_needed = thumb_state != "ok" || (is_light && stats_state != "ok");
    if !measure_needed {
        drop(_permit);
        identify::refresh(state, frame_id).await?;
        return Ok(());
    }

    let opts_bayer = bayer.as_deref().and_then(|b| b.parse().ok());
    let opts_row_order = match row_order.as_deref() {
        Some("BOTTOM-UP") => Some(astro_core::model::RowOrder::BottomUp),
        Some("TOP-DOWN") => Some(astro_core::model::RowOrder::TopDown),
        _ => None,
    };

    let started = std::time::Instant::now();
    let computed =
        tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, Option<stats::FrameStats>)> {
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

    // 3. Offer a name for the field. Database-only and cheap, so it runs
    //    outside the CPU permit and after every frame, solved or not.
    identify::refresh(state, frame_id).await?;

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
    // that will never finish. `held/` is a directory, so `remove_file` skips it
    // and the files waiting on a confirmation survive the restart — which is the
    // point of them.
    if let Ok(entries) = std::fs::read_dir(state.config.staging_dir()) {
        for e in entries.flatten() {
            let _ = std::fs::remove_file(e.path());
        }
    }

    // A job marked running when the process died is not running any more.
    // `needs_confirmation` is deliberately not in this list: it is a question
    // waiting for an answer, not an import in flight.
    sqlx::query(
        "UPDATE ingest_jobs SET state = 'failed', error = 'interrupted by server restart',
            finished_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE state IN ('queued', 'discovering', 'running')",
    )
    .execute(&state.db.write)
    .await?;

    // Held staging survives restarts, but not forever: a confirmation nobody
    // ever answered would otherwise pin its files on disk indefinitely. An
    // interrupted job can no longer be confirmed, so its held items and their
    // bytes go together.
    sqlx::query(
        "UPDATE ingest_items SET state = 'skipped',
             error = 'not added: the import was interrupted before you confirmed'
         WHERE state = 'held' AND job_id IN
             (SELECT id FROM ingest_jobs WHERE state NOT IN ('needs_confirmation'))",
    )
    .execute(&state.db.write)
    .await?;

    let live: Vec<i64> =
        sqlx::query_scalar("SELECT DISTINCT job_id FROM ingest_items WHERE state = 'held'")
            .fetch_all(&state.db.read)
            .await?;
    if let Ok(entries) = std::fs::read_dir(state.config.staging_dir().join("held")) {
        for e in entries.flatten() {
            let keep = e
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<i64>().ok())
                .is_some_and(|id| live.contains(&id));
            if !keep {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }

    // Anything left in the solver's scratch directory belongs to a solve that
    // will never finish; the sidecars are regenerated on the next attempt.
    if let Ok(entries) = std::fs::read_dir(state.config.solve_dir()) {
        for e in entries.flatten() {
            let _ = std::fs::remove_file(e.path());
        }
    }

    // Derived products whose file has vanished behind our back.
    //
    // The row is *retired* or *superseded*, never deleted: it still records what
    // a master was built from and what a calibration applied, and that
    // provenance stays worth having even once the bytes are gone. Deleting it
    // would also fail — `calibrated_frame_masters` holds a RESTRICT reference —
    // which is the schema making the same argument.
    for (table, column, label) in [
        ("calibration_masters", "is_retired", "master"),
        ("calibrated_frames", "is_superseded", "calibrated frame"),
    ] {
        let rows = sqlx::query(&format!("SELECT id, path FROM {table} WHERE {column} = 0"))
            .fetch_all(&state.db.read)
            .await?;
        let mut missing = 0;
        for row in &rows {
            let path: String = row.get(1);
            if state.config.library_root.join(&path).exists() {
                continue;
            }
            sqlx::query(&format!("UPDATE {table} SET {column} = 1 WHERE id = ?"))
                .bind(row.get::<i64, _>(0))
                .execute(&state.db.write)
                .await?;
            missing += 1;
        }
        if missing > 0 {
            tracing::warn!(
                count = missing,
                kind = label,
                "files are missing; rows retired"
            );
        }
    }

    // Re-queue deferred work that never ran.
    let todo = sqlx::query(
        "SELECT id FROM frames
         WHERE materialized = 1 AND deleted_at IS NULL
           AND (thumb_state = 'pending' OR stats_state = 'pending' OR solve_state = 'pending')
         LIMIT 5000",
    )
    .fetch_all(&state.db.read)
    .await?;
    for row in &todo {
        state.ingest.defer(row.get(0));
    }
    if !todo.is_empty() {
        tracing::info!(
            count = todo.len(),
            "re-queued pending thumbnails and statistics"
        );
    }

    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db::Db;
    use clap::Parser;
    use std::collections::HashMap;

    /// A test harness: an in-memory database plus a real temporary library tree,
    /// since the ingest pipeline's job is largely to move files around.
    ///
    /// Shared with `identify`'s tests, which need real imported frames to have
    /// something to identify.
    pub(crate) struct Harness {
        pub state: AppState,
        _dir: tempfile::TempDir,
        pub source: PathBuf,
        /// The deferred queue's receiving end, kept so a test can drain it.
        /// Production spawns a worker on this; here it is drained on demand so
        /// tests stay deterministic.
        deferred: tokio::sync::Mutex<mpsc::UnboundedReceiver<i64>>,
    }

    impl Harness {
        pub(crate) async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let library = dir.path().join("library");
            let source = dir.path().join("captures");
            std::fs::create_dir_all(&source).unwrap();

            let config =
                Config::parse_from(["astro-server", "--library-root", library.to_str().unwrap()]);
            for d in [
                config.library_root.clone(),
                config.data_dir(),
                config.staging_dir(),
                config.thumbs_dir(),
            ] {
                std::fs::create_dir_all(d).unwrap();
            }

            let (ingest, rx) = spawn(1);
            Harness {
                state: AppState {
                    db: Db::open_in_memory().await.unwrap(),
                    config: Arc::new(config),
                    ingest,
                },
                _dir: dir,
                source,
                deferred: tokio::sync::Mutex::new(rx),
            }
        }

        /// Run the deferred stage for everything queued so far, and return how
        /// many frames were processed.
        ///
        /// Solving is skipped (no binary in CI) and thumbnails are cheap on a
        /// 16x16 frame, so what this really exercises is the identification pass.
        pub(crate) async fn drain_deferred(&self) -> usize {
            let mut rx = self.deferred.lock().await;
            let mut done = 0;
            while let Ok(frame_id) = rx.try_recv() {
                process_deferred(&self.state, frame_id)
                    .await
                    .expect("deferred processing");
                done += 1;
            }
            done
        }

        /// Write a synthetic FITS file into the fake capture directory.
        pub(crate) fn write_frame(&self, relative: &str, cards: &[(&str, &str)]) -> PathBuf {
            self.write_frame_with(relative, cards, |i| (i % 97) as u16)
        }

        /// As [`Harness::write_frame`], with control over the pixel values.
        ///
        /// The stacking tests need to assert arithmetic, which means knowing what
        /// went in; `write_frame`'s ramp is only designed to make two frames hash
        /// differently.
        pub(crate) fn write_frame_with(
            &self,
            relative: &str,
            cards: &[(&str, &str)],
            pixel: impl Fn(usize) -> u16,
        ) -> PathBuf {
            let path = self.source.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, build_fits_with(cards, pixel)).unwrap();
            path
        }

        /// Wait for any job — scan, upload, stack or calibrate — to reach a
        /// terminal state.
        pub(crate) async fn await_job(&self, job_id: i64) -> Result<JobProgress> {
            for _ in 0..600 {
                let p = job_progress(&self.state, job_id).await?;
                if matches!(
                    p.state.as_str(),
                    "done" | "failed" | "cancelled" | "needs_confirmation"
                ) {
                    return Ok(p);
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            anyhow::bail!("job {job_id} did not finish in time");
        }

        pub(crate) async fn scan(&self) -> Result<i64> {
            self.scan_from(self.source.clone(), false).await
        }

        async fn scan_from(&self, root: PathBuf, delete_source: bool) -> Result<i64> {
            self.scan_with(root, delete_source, ImportOverrides::default())
                .await
        }

        async fn scan_overridden(&self, overrides: ImportOverrides) -> Result<i64> {
            self.scan_with(self.source.clone(), false, overrides).await
        }

        pub(crate) async fn scan_with(
            &self,
            root: PathBuf,
            delete_source: bool,
            overrides: ImportOverrides,
        ) -> Result<i64> {
            let job_id = start_scan(self.state.clone(), root, delete_source, overrides).await?;
            // start_scan spawns the job; wait for it to reach a terminal state.
            for _ in 0..600 {
                let p = job_progress(&self.state, job_id).await?;
                if matches!(
                    p.state.as_str(),
                    "done" | "failed" | "cancelled" | "needs_confirmation"
                ) {
                    return Ok(job_id);
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            anyhow::bail!("scan job did not finish in time");
        }

        async fn progress(&self, job_id: i64) -> JobProgress {
            job_progress(&self.state, job_id).await.unwrap()
        }

        pub(crate) async fn count(&self, sql: &str) -> i64 {
            sqlx::query_scalar(sql)
                .fetch_one(&self.state.db.read)
                .await
                .unwrap()
        }

        /// One scalar of any type, for the assertions that are about a value
        /// rather than a tally.
        pub(crate) async fn one<T>(&self, sql: &str) -> T
        where
            T: for<'r> sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite> + Send + Unpin,
        {
            sqlx::query_scalar(sql)
                .fetch_one(&self.state.db.read)
                .await
                .unwrap()
        }
    }

    /// Build a small but structurally valid FITS file: header blocks plus a
    /// 16x16 unsigned-16 image, sized so `NAXIS1`/`NAXIS2` and the data agree.
    pub(crate) fn build_fits(extra: &[(&str, &str)]) -> Vec<u8> {
        // Deterministic pixel values, varied enough that two frames differing
        // only in a header card still hash differently via that header.
        build_fits_with(extra, |i| (i % 97) as u16)
    }

    /// [`build_fits`] with the physical pixel values chosen by the caller, for
    /// tests that assert on arithmetic rather than on bookkeeping.
    pub(crate) fn build_fits_with(extra: &[(&str, &str)], pixel: impl Fn(usize) -> u16) -> Vec<u8> {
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
        for i in 0..(16 * 16) {
            // BZERO = 32768, so physical p is stored as p - 32768.
            let v = (pixel(i) as i32 - 32768) as i16;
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

    pub(crate) fn as_cards<'a>(v: &'a [(&'static str, String)]) -> Vec<(&'a str, &'a str)> {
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
        assert!(
            row.get::<Option<i64>, _>(5).is_some(),
            "target not resolved"
        );

        assert!(
            path.starts_with("data/sessions/") && path.contains("/lights/m-31/p00/"),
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

        let value: String =
            sqlx::query_scalar("SELECT value FROM frame_headers WHERE keyword = 'OBJECT'")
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
            let cards = light(&format!("2026-07-25T22:1{i}:03.250"), "Ha", "300.0");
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
        std::fs::write(
            h.source.join("broken.fits"),
            b"this is not a FITS file at all",
        )
        .unwrap();
        let cards2 = light("2026-07-25T22:20:03.250", "Ha", "300.0");
        h.write_frame("c.fits", &as_cards(&cards2));

        let job = h.scan().await.unwrap();
        let p = h.progress(job).await;
        assert_eq!(p.total, 3);
        assert_eq!(p.imported, 2, "one bad file must not stop the others");
        assert_eq!(p.failed, 1);

        let stage: String =
            sqlx::query_scalar("SELECT stage_failed FROM ingest_items WHERE state = 'failed'")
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

    /// Cooled darks used to accumulate into one shared, sessionless group — the
    /// dark library. Since `0011` every group carries its session, so two nights
    /// are two groups whatever the camera's cooling, and reuse happens by copying
    /// a master rather than by sharing a set.
    #[tokio::test]
    async fn cooled_darks_from_two_nights_form_one_group_per_session() {
        let h = Harness::new().await;
        for (i, date) in ["2026-07-25T23:00:00.000", "2026-08-14T23:00:00.000"]
            .iter()
            .enumerate()
        {
            let c = calibration("Dark", date, "300.0");
            h.write_frame(&format!("d{i}.fits"), &as_cards(&c));
        }
        h.scan().await.unwrap();

        // The camera being cooled no longer makes the group shared: each night's
        // darks form their own set, owned by that night.
        let groups = h
            .count("SELECT COUNT(*) FROM calibration_groups WHERE group_type = 'dark'")
            .await;
        assert_eq!(groups, 2, "each session owns its own dark set");
        assert_eq!(
            h.count(
                "SELECT COUNT(*) FROM calibration_groups
                  WHERE group_type = 'dark' AND session_id IS NULL"
            )
            .await,
            0,
            "no calibration group may be sessionless: the matcher refuses those"
        );
        let counts: Vec<i64> = sqlx::query_scalar(
            "SELECT frame_count FROM calibration_groups WHERE group_type = 'dark' ORDER BY id",
        )
        .fetch_all(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(counts, vec![1, 1]);

        // On disk each dark stays with the session it was shot in, as it always
        // has — the tree already worked this way before the groups did.
        let paths: Vec<String> = sqlx::query_scalar("SELECT path FROM frames ORDER BY id")
            .fetch_all(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(paths.len(), 2);
        for p in &paths {
            assert!(
                p.starts_with("data/sessions/") && p.contains("/darks/zwo"),
                "{p}"
            );
        }
        assert_ne!(
            paths[0].split('/').nth(2),
            paths[1].split('/').nth(2),
            "two nights are two session directories: {paths:?}"
        );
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
            path.starts_with("data/sessions/") && path.contains("/darks/"),
            "darks belong under their session: {path}"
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
            h.write_frame(&format!("Light/l{i}.fits",), &as_cards(&c));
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
        assert!(
            why.contains("300") && why.contains("180"),
            "unhelpful: {why}"
        );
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

    /// Cooling no longer buys cross-session reuse: this is the same refusal as the
    /// uncooled case above, and the explanation has to name the way out, since
    /// "the setpoint matches, why not?" is the obvious question here.
    #[tokio::test]
    async fn a_cooled_dark_from_another_night_is_also_refused_and_says_why() {
        let h = Harness::new().await;
        let c = light("2026-08-14T22:00:00.000", "Ha", "300.0");
        h.write_frame("l.fits", &as_cards(&c));
        let d = calibration("Dark", "2026-07-25T23:00:00.000", "300.0");
        h.write_frame("d.fits", &as_cards(&d));
        h.scan().await.unwrap();

        let report = crate::matcher::run(&h.state.db, None).await.unwrap();
        assert_eq!(
            h.count("SELECT COUNT(*) FROM calibration_assignments WHERE role='dark'")
                .await,
            0
        );
        let miss = report
            .unmatched
            .iter()
            .find(|u| u.role == "dark")
            .expect("the dark role must be reported as unmatched");
        let why = miss.nearest_miss.clone().unwrap_or_default();
        assert!(
            why.contains("copy it into this session"),
            "unhelpful: {why}"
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

        let (frame_id, hash): (i64, String) = sqlx::query_as("SELECT id, content_hash FROM frames")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();

        // The frame is browsable before the pixels have been read at all.
        let pending: String = sqlx::query_scalar("SELECT thumb_state FROM frames WHERE id = ?")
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

        let thumb = h.state.config.library_root.join(library::thumb_path(&hash));
        assert!(thumb.exists(), "no thumbnail at {thumb:?}");
        assert!(std::fs::read(&thumb).unwrap().starts_with(&[0xFF, 0xD8]));

        // A 16x16 test frame has no stars, so the row exists with the shape
        // metrics left null rather than filled with noise.
        let stats_state: String = sqlx::query_scalar("SELECT stats_state FROM frames WHERE id = ?")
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

        let name: String =
            sqlx::query_scalar("SELECT t.name FROM frames f JOIN targets t ON t.id = f.target_id")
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
            h.count("SELECT COUNT(*) FROM frames WHERE needs_review = 1")
                .await,
            0
        );
    }

    #[tokio::test]
    async fn an_explicit_type_rescues_frames_with_no_imagetyp() {
        // The symmetric case to the date: the pipeline refuses to guess what a
        // typeless file is, and until there was somewhere to say, that refusal
        // was final.
        let h = Harness::new().await;
        let mut c = light("2026-07-25T22:14:03.250", "Ha", "300.0");
        c.retain(|(k, _)| *k != "IMAGETYP");
        // A directory name that says nothing, so the path fallback cannot rescue
        // it either — `capture/` is exactly the real-world shape of this.
        h.write_frame("capture/x.fits", &as_cards(&c));

        let job = h.scan().await.unwrap();
        let p = h.progress(job).await;
        assert_eq!((p.imported, p.skipped), (0, 1), "{p:?}");

        let job = h
            .scan_overridden(ImportOverrides {
                frame_type: Some(FrameType::Dark),
                ..Default::default()
            })
            .await
            .unwrap();
        let p = h.progress(job).await;
        assert_eq!((p.imported, p.skipped), (1, 0), "{p:?}");

        assert_eq!(
            h.one::<String>("SELECT frame_type FROM frames").await,
            "dark"
        );
        // And it must not then be queued to ask about the very type supplied.
        assert_eq!(
            h.count("SELECT COUNT(*) FROM frames WHERE needs_review = 1")
                .await,
            0
        );
    }

    #[tokio::test]
    async fn an_explicit_type_overrides_the_header_and_the_refusal() {
        // Two separate claims. The first: a header that says one thing and a
        // user who says another — the user wins, because they chose the files.
        let h = Harness::new().await;
        h.write_frame(
            "a.fits",
            &as_cards(&light("2026-07-25T22:14:03.250", "Ha", "300.0")),
        );
        let job = h
            .scan_overridden(ImportOverrides {
                frame_type: Some(FrameType::Flat),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(h.progress(job).await.imported, 1);
        assert_eq!(
            h.one::<String>("SELECT frame_type FROM frames").await,
            "flat"
        );

        // The second: a type we deliberately refuse to import is still refused
        // by default, and still importable when asserted. A capture folder full
        // of focus runs must not silently become lights, but hand-picked files
        // whose header a script mangled must not be unimportable either.
        let h = Harness::new().await;
        let mut c = light("2026-07-25T22:14:03.250", "Ha", "300.0");
        for (k, v) in c.iter_mut() {
            if *k == "IMAGETYP" {
                *v = "'FOCUS'".to_string();
            }
        }
        h.write_frame("f.fits", &as_cards(&c));

        let job = h.scan().await.unwrap();
        assert_eq!(h.progress(job).await.skipped, 1, "focus runs still skipped");

        let job = h
            .scan_overridden(ImportOverrides {
                frame_type: Some(FrameType::Light),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(h.progress(job).await.imported, 1);
    }

    #[tokio::test]
    async fn the_asserted_type_survives_the_job_row_it_is_stored_on() {
        // A held job re-reads its overrides from `ingest_jobs` when confirmed,
        // so a type that did not round-trip through the column would silently
        // revert to whatever the header said on the second pass.
        let h = Harness::new().await;
        h.write_frame(
            "a.fits",
            &as_cards(&light("2026-07-25T22:14:03.250", "Ha", "300.0")),
        );
        let job = h
            .scan_overridden(ImportOverrides {
                frame_type: Some(FrameType::DarkFlat),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(h.progress(job).await.imported, 1);

        let reloaded = ImportOverrides::load(&h.state.db.read, job).await;
        assert_eq!(reloaded.frame_type, Some(FrameType::DarkFlat));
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
        for (i, (ra, dec)) in [
            ("'00 42 44.3'", "'+41 16 09'"),
            ("'00 48 00.0'", "'+41 16 09'"),
        ]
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
        let flagged = h
            .count("SELECT COUNT(*) FROM frames WHERE needs_review = 1")
            .await;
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
            h.count("SELECT COUNT(*) FROM frames WHERE needs_review = 1")
                .await,
            1,
            "the off-centre frame should ask rather than split the target"
        );
    }

    #[tokio::test]
    async fn dithering_does_not_create_panels_even_in_mosaic_mode() {
        // A dither is a few arcseconds; the panel tolerance is a fraction of the
        // field of view, so it must stay well inside one panel.
        let h = Harness::new().await;
        for (i, ra) in ["'00 42 44.3'", "'00 42 44.9'", "'00 42 43.7'"]
            .iter()
            .enumerate()
        {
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
            h.count("SELECT COUNT(*) FROM frames WHERE needs_review = 1")
                .await,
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
        //
        // Both frames go into *one* session deliberately. Age is the rejection
        // under test, and a flat left in its own session would be refused for
        // belonging to another one long before the age rule was reached — that
        // refusal is not overridable by hand, and [`matcher::assign_manual`] would
        // not let this test pin it.
        let h = Harness::new().await;
        let session = h.new_session().await;
        let c = light("2026-08-20T22:00:00.000", "Ha", "300.0");
        h.write_frame("l.fits", &as_cards(&c));
        let mut f = light("2026-07-25T05:00:00.000", "Ha", "2.0"); // ~26 days earlier
        f[0] = ("IMAGETYP", "'Flat Frame'".to_string());
        h.write_frame("f.fits", &as_cards(&f));
        h.scan_overridden(ImportOverrides {
            session_id: Some(session),
            confirm_mismatch: true,
            ..Default::default()
        })
        .await
        .unwrap();

        let report = crate::matcher::run(&h.state.db, None).await.unwrap();
        assert!(
            report.unmatched.iter().any(|u| u.role == "flat"),
            "the flat should be too old to match automatically"
        );

        let light_id: i64 = sqlx::query_scalar("SELECT id FROM frames WHERE frame_type = 'light'")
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
            cands[0]
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("day limit"),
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

        let light_id: i64 = sqlx::query_scalar("SELECT id FROM frames WHERE frame_type = 'light'")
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
        let cleared =
            crate::matcher::unpin(&h.state.db, astro_core::model::CalibRole::Flat, &[light_id])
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
                ..Default::default()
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
        assert_eq!(
            row.get::<Option<String>, _>(1).as_deref(),
            Some("2026-07-25")
        );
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

    // ── Sessions you create yourself ─────────────────────────────────────────

    impl Harness {
        /// Create the kind of session the Sessions tab creates: empty.
        async fn new_session(&self) -> i64 {
            sqlx::query_scalar("INSERT INTO sessions (is_confirmed) VALUES (1) RETURNING id")
                .fetch_one(&self.state.db.write)
                .await
                .unwrap()
        }

        async fn scan_into(&self, session_id: i64) -> Result<i64> {
            self.scan_overridden(ImportOverrides {
                session_id: Some(session_id),
                ..Default::default()
            })
            .await
        }
    }

    #[tokio::test]
    async fn an_empty_session_takes_its_date_from_the_frames_put_in_it() {
        // The whole point of creating a session before you have anything to say
        // about it: the files tell it when it was.
        let h = Harness::new().await;
        let session = h.new_session().await;

        let night: Option<String> =
            sqlx::query_scalar("SELECT night_of FROM sessions WHERE id = ?")
                .bind(session)
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        assert!(night.is_none(), "a new session should not claim a date");

        h.write_frame(
            "a.fits",
            &as_cards(&light("2026-07-25T22:14:03.250", "Ha", "300.0")),
        );
        h.scan_into(session).await.unwrap();

        let night: String = sqlx::query_scalar("SELECT night_of FROM sessions WHERE id = ?")
            .bind(session)
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(night, "2026-07-25");

        let frame_session: i64 = sqlx::query_scalar("SELECT session_id FROM frames")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(frame_session, session);
    }

    #[tokio::test]
    async fn calibration_frames_join_the_session_they_were_added_to_not_the_one_their_date_implies()
    {
        // Dawn flats shot after midnight, and darks shot the following evening,
        // both belong to the run — which is exactly what the date cannot tell us.
        let h = Harness::new().await;
        let session = h.new_session().await;

        let mut flat = light("2026-07-26T04:30:00.000", "Ha", "3.0");
        for (k, v) in flat.iter_mut() {
            if *k == "IMAGETYP" {
                *v = "'Flat Field'".to_string();
            }
        }
        h.write_frame("flat.fits", &as_cards(&flat));

        let mut dark = light("2026-07-27T21:00:00.000", "Ha", "300.0");
        for (k, v) in dark.iter_mut() {
            if *k == "IMAGETYP" {
                *v = "'Dark Frame'".to_string();
            }
        }
        h.write_frame("dark.fits", &as_cards(&dark));

        h.scan_overridden(ImportOverrides {
            session_id: Some(session),
            // Two different nights in one session is precisely the assertion
            // being made here, so it is confirmed up front.
            confirm_mismatch: true,
            ..Default::default()
        })
        .await
        .unwrap();

        let elsewhere = h
            .count(&format!(
                "SELECT COUNT(*) FROM frames WHERE session_id IS NOT {session}"
            ))
            .await;
        assert_eq!(elsewhere, 0, "every frame should be in the named session");
        assert_eq!(
            h.count("SELECT COUNT(*) FROM sessions").await,
            1,
            "no session should have been invented from the dates"
        );
    }

    /// A session spanning two nights is a normal thing to want, and filing a
    /// frame does not depend on the night agreeing, so this imports and says so
    /// rather than stopping to ask.
    #[tokio::test]
    async fn a_frame_from_another_night_is_imported_with_a_warning() {
        let h = Harness::new().await;
        let session = h.new_session().await;

        h.write_frame(
            "first.fits",
            &as_cards(&light("2026-07-25T22:00:00.000", "Ha", "300.0")),
        );
        h.scan_into(session).await.unwrap();
        assert_eq!(h.count("SELECT COUNT(*) FROM frames").await, 1);

        // A second night, dropped into the same session.
        std::fs::remove_file(h.source.join("first.fits")).unwrap();
        h.write_frame(
            "second.fits",
            &as_cards(&light("2026-07-30T22:00:00.000", "Ha", "300.0")),
        );
        let job = h.scan_into(session).await.unwrap();

        let p = h.progress(job).await;
        assert_eq!(p.state, "done", "{p:?}");
        assert_eq!((p.held, p.imported, p.warnings), (0, 1, 1), "{p:?}");
        assert!(
            p.notices[0].reason.contains("2026-07-30"),
            "the warning should name the offending night: {:?}",
            p.notices
        );
        assert_eq!(
            h.count("SELECT COUNT(*) FROM frames").await,
            2,
            "the frame belongs to the session the user aimed it at"
        );
        let in_session = h
            .count(&format!(
                "SELECT COUNT(*) FROM frames WHERE session_id = {session}"
            ))
            .await;
        assert_eq!(in_session, 2);
    }

    /// The train is the one disagreement still worth stopping for: it decides
    /// which calibration masters the frame will be matched against, so a wrong
    /// session picked from a list should not silently acquire someone else's rig.
    #[tokio::test]
    async fn a_frame_from_another_train_is_held_until_confirmed() {
        let h = Harness::new().await;
        let session = h.new_session().await;

        h.write_frame(
            "first.fits",
            &as_cards(&light("2026-07-25T22:00:00.000", "Ha", "300.0")),
        );
        h.scan_into(session).await.unwrap();
        assert_eq!(h.count("SELECT COUNT(*) FROM frames").await, 1);

        // Same night, other rig.
        std::fs::remove_file(h.source.join("first.fits")).unwrap();
        let mut other = light("2026-07-25T23:00:00.000", "Ha", "300.0");
        other.retain(|(k, _)| *k != "TELESCOP" && *k != "FOCALLEN");
        other.push(("TELESCOP", "'RedCat 51'".to_string()));
        other.push(("FOCALLEN", "250.0".to_string()));
        h.write_frame("second.fits", &as_cards(&other));
        let job = h.scan_into(session).await.unwrap();

        let p = h.progress(job).await;
        assert_eq!(p.state, "needs_confirmation", "{p:?}");
        assert_eq!((p.held, p.imported), (1, 0), "{p:?}");
        assert!(
            p.mismatches[0].reason.contains("shot through"),
            "the reason should name the trains: {:?}",
            p.mismatches
        );
        assert_eq!(
            h.count("SELECT COUNT(*) FROM frames").await,
            1,
            "nothing may be written while the question is open"
        );

        // Say yes, and it lands without the file being offered again.
        let imported = confirm_held(&h.state, job).await.unwrap();
        assert_eq!(imported, 1);
        assert_eq!(h.count("SELECT COUNT(*) FROM frames").await, 2);
        assert_eq!(h.progress(job).await.state, "done");
    }

    /// The session edit form sends every field it has, so clearing the date box
    /// used to store `night_of = ''` — a night no frame can ever match, which
    /// held the entire upload starting with its first file.
    #[tokio::test]
    async fn a_session_whose_date_was_left_blank_holds_nothing() {
        let h = Harness::new().await;
        let session = h.new_session().await;
        sqlx::query("UPDATE sessions SET night_of = '' WHERE id = ?")
            .bind(session)
            .execute(&h.state.db.write)
            .await
            .unwrap();

        h.write_frame(
            "first.fits",
            &as_cards(&light("2026-07-19T01:56:44.000", "Ha", "300.0")),
        );
        let job = h.scan_into(session).await.unwrap();

        let p = h.progress(job).await;
        assert_eq!((p.held, p.imported), (0, 1), "{p:?}");

        // And the blank is filled in with the night the frame actually implies,
        // rather than being left for the next import to trip over.
        let night: Option<String> =
            sqlx::query_scalar("SELECT night_of FROM sessions WHERE id = ?")
                .bind(session)
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        assert_eq!(night.as_deref(), Some("2026-07-18"));
    }

    /// A session with no stated night takes its night from the frames already in
    /// it, and that has to be their *night*, not the UTC date on their DATE-OBS.
    /// Anything shot after midnight UTC differs between the two, which used to
    /// hold every frame of the night after the first one landed.
    #[tokio::test]
    async fn frames_from_the_same_night_after_midnight_are_not_held() {
        let h = Harness::new().await;
        let session = h.new_session().await;

        // 00:30 UTC: still the night of the 25th, but the 26th by calendar date.
        h.write_frame(
            "first.fits",
            &as_cards(&light("2026-07-26T00:30:00.000", "Ha", "300.0")),
        );
        h.scan_into(session).await.unwrap();
        assert_eq!(h.count("SELECT COUNT(*) FROM frames").await, 1);

        std::fs::remove_file(h.source.join("first.fits")).unwrap();
        h.write_frame(
            "second.fits",
            &as_cards(&light("2026-07-26T01:00:00.000", "Ha", "300.0")),
        );
        let job = h.scan_into(session).await.unwrap();

        let p = h.progress(job).await;
        assert_eq!((p.held, p.imported), (0, 1), "{p:?}");
        assert_eq!(p.state, "done", "{p:?}");
    }

    #[tokio::test]
    async fn discarding_held_frames_leaves_the_library_untouched() {
        let h = Harness::new().await;
        let session = h.new_session().await;

        h.write_frame(
            "first.fits",
            &as_cards(&light("2026-07-25T22:00:00.000", "Ha", "300.0")),
        );
        h.scan_into(session).await.unwrap();

        // A train the session has not seen, which is what still holds a frame.
        std::fs::remove_file(h.source.join("first.fits")).unwrap();
        let mut other = light("2026-07-25T23:00:00.000", "Ha", "300.0");
        other.retain(|(k, _)| *k != "TELESCOP" && *k != "FOCALLEN");
        other.push(("TELESCOP", "'RedCat 51'".to_string()));
        other.push(("FOCALLEN", "250.0".to_string()));
        let original = h.write_frame("second.fits", &as_cards(&other));
        let job = h.scan_into(session).await.unwrap();

        assert_eq!(discard_held(&h.state, job).await.unwrap(), 1);
        assert_eq!(h.count("SELECT COUNT(*) FROM frames").await, 1);
        assert_eq!(h.progress(job).await.state, "done");
        assert!(
            original.exists(),
            "declining to add a frame must never delete the user's file"
        );
    }

    #[tokio::test]
    async fn frames_of_the_same_night_are_never_questioned() {
        // The check exists to catch a mistake, not to make every import a dialog.
        let h = Harness::new().await;
        let session = h.new_session().await;

        h.write_frame(
            "a.fits",
            &as_cards(&light("2026-07-25T22:00:00.000", "Ha", "300.0")),
        );
        h.scan_into(session).await.unwrap();

        std::fs::remove_file(h.source.join("a.fits")).unwrap();
        h.write_frame(
            "b.fits",
            &as_cards(&light("2026-07-26T01:30:00.000", "Ha", "300.0")),
        );
        let job = h.scan_into(session).await.unwrap();

        let p = h.progress(job).await;
        // 01:30 is before the noon boundary, so it is still the 25th's night.
        assert_eq!((p.held, p.imported), (0, 1), "{p:?}");
    }

    // ── The trash ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn a_trashed_frame_leaves_the_library_but_keeps_its_file() {
        let h = Harness::new().await;
        h.write_frame(
            "a.fits",
            &as_cards(&light("2026-07-25T22:00:00.000", "Ha", "300.0")),
        );
        h.scan().await.unwrap();

        let (id, path): (i64, String) = sqlx::query_as("SELECT id, path FROM frames")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();

        crate::trash::trash(&h.state, &[id]).await.unwrap();

        assert_eq!(
            h.count("SELECT COUNT(*) FROM v_frames_full").await,
            0,
            "a trashed frame must be invisible to the library"
        );
        assert!(
            h.state.config.library_root.join(&path).exists(),
            "the file is what makes this reversible; it stays until purged"
        );

        crate::trash::restore(&h.state, &[id]).await.unwrap();
        assert_eq!(h.count("SELECT COUNT(*) FROM v_frames_full").await, 1);
    }

    #[tokio::test]
    async fn trashing_a_calibration_frame_shrinks_its_group() {
        // The matcher's "thin set" penalty reads frame_count, so a group whose
        // frames are in the trash must stop claiming them.
        let h = Harness::new().await;
        for i in 0..3 {
            let mut cards = light(&format!("2026-07-25T23:0{i}:00.000"), "Ha", "300.0");
            for (k, v) in cards.iter_mut() {
                if *k == "IMAGETYP" {
                    *v = "'Dark Frame'".to_string();
                }
            }
            h.write_frame(&format!("d{i}.fits"), &as_cards(&cards));
        }
        h.scan().await.unwrap();

        assert_eq!(
            h.count("SELECT frame_count FROM calibration_groups").await,
            3
        );

        let id: i64 = sqlx::query_scalar("SELECT id FROM frames LIMIT 1")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        crate::trash::trash(&h.state, &[id]).await.unwrap();
        assert_eq!(
            h.count("SELECT frame_count FROM calibration_groups").await,
            2
        );

        crate::trash::restore(&h.state, &[id]).await.unwrap();
        assert_eq!(
            h.count("SELECT frame_count FROM calibration_groups").await,
            3
        );
    }

    #[tokio::test]
    async fn purging_removes_the_file_the_thumbnail_and_the_row() {
        let h = Harness::new().await;
        h.write_frame(
            "a.fits",
            &as_cards(&light("2026-07-25T22:00:00.000", "Ha", "300.0")),
        );
        h.scan().await.unwrap();

        let (id, path, hash): (i64, String, String) =
            sqlx::query_as("SELECT id, path, content_hash FROM frames")
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();

        // Stand in for the deferred worker, which does not run in tests.
        let thumb = h.state.config.library_root.join(library::thumb_path(&hash));
        std::fs::create_dir_all(thumb.parent().unwrap()).unwrap();
        std::fs::write(&thumb, b"jpeg").unwrap();

        // Purging only ever touches the trash.
        assert_eq!(crate::trash::purge(&h.state, &[id]).await.unwrap(), 0);

        crate::trash::trash(&h.state, &[id]).await.unwrap();
        assert_eq!(crate::trash::purge(&h.state, &[id]).await.unwrap(), 1);

        assert_eq!(h.count("SELECT COUNT(*) FROM frames").await, 0);
        assert_eq!(h.count("SELECT COUNT(*) FROM frame_headers").await, 0);
        assert!(!h.state.config.library_root.join(&path).exists());
        assert!(!thumb.exists());
    }

    #[tokio::test]
    async fn only_frames_past_the_retention_window_are_purged() {
        let h = Harness::new().await;
        for i in 0..2 {
            h.write_frame(
                &format!("a{i}.fits"),
                &as_cards(&light(&format!("2026-07-2{i}T22:00:00.000"), "Ha", "300.0")),
            );
        }
        h.scan().await.unwrap();

        let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM frames ORDER BY id")
            .fetch_all(&h.state.db.read)
            .await
            .unwrap();
        crate::trash::trash(&h.state, &ids).await.unwrap();

        // Age one of them past the 30-day default.
        sqlx::query(
            "UPDATE frames SET deleted_at = strftime('%Y-%m-%dT%H:%M:%fZ','now','-40 days')
             WHERE id = ?",
        )
        .bind(ids[0])
        .execute(&h.state.db.write)
        .await
        .unwrap();

        assert_eq!(crate::trash::purge_expired(&h.state).await.unwrap(), 1);
        let left: i64 = sqlx::query_scalar("SELECT id FROM frames")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(left, ids[1], "the recently deleted frame must survive");
    }

    #[tokio::test]
    async fn re_importing_a_trashed_file_brings_it_back() {
        // The first thing anyone would try in order to undo a deletion.
        let h = Harness::new().await;
        h.write_frame(
            "a.fits",
            &as_cards(&light("2026-07-25T22:00:00.000", "Ha", "300.0")),
        );
        h.scan().await.unwrap();

        let id: i64 = sqlx::query_scalar("SELECT id FROM frames")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        crate::trash::trash(&h.state, &[id]).await.unwrap();

        let job = h.scan().await.unwrap();
        let p = h.progress(job).await;
        assert_eq!((p.imported, p.duplicates), (1, 0), "{p:?}");
        assert_eq!(h.count("SELECT COUNT(*) FROM v_frames_full").await, 1);
        assert_eq!(
            h.count("SELECT COUNT(*) FROM frames").await,
            1,
            "restoring must reuse the row, not add a second one"
        );
    }

    #[tokio::test]
    async fn a_session_cannot_be_deleted_while_it_holds_frames() {
        let h = Harness::new().await;
        let session = h.new_session().await;
        h.write_frame(
            "a.fits",
            &as_cards(&light("2026-07-25T22:00:00.000", "Ha", "300.0")),
        );
        h.scan_into(session).await.unwrap();

        let held: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM frames WHERE session_id = ? AND deleted_at IS NULL",
        )
        .bind(session)
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(held, 1, "the API refuses to delete while this is non-zero");

        // Trashing the frames is enough to make the session deletable: the
        // refusal counts what is live, not what has ever been there.
        let id: i64 = sqlx::query_scalar("SELECT id FROM frames")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        crate::trash::trash(&h.state, &[id]).await.unwrap();
        let held: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM frames WHERE session_id = ? AND deleted_at IS NULL",
        )
        .bind(session)
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(held, 0);
    }
}
