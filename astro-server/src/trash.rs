//! Deleting a frame, reversibly.
//!
//! # Why a trash and not a delete
//!
//! Frames are the only thing in the library that cannot be recreated cheaply.
//! Everything else — targets, panels, trains, projects — is derived and can be
//! rebuilt by re-importing, and the raw frames a calibrated light came from were
//! never kept here. A mis-click that destroys a night of subs is unrecoverable
//! in a way that nothing else here is, so deletion is staged: the frame leaves
//! the library immediately, and stops being real only after the retention
//! window (`meta.trash_retention_days`) has passed.
//!
//! # How it works
//!
//! `frames.deleted_at` is the entire mechanism. The row stays, the file stays
//! exactly where it is, and every query and view filters on `deleted_at IS NULL`.
//! That has two consequences worth stating:
//!
//! - **Restoring costs nothing.** No file is moved, so there is no half-restored
//!   state to recover from and no second copy of a 50 MB frame on disk.
//! - **The hash stays claimed.** `content_hash` is UNIQUE across trashed rows
//!   too, so re-importing a file you trashed lands on the ingest's duplicate
//!   branch, which restores it. Dropping the folder back in is a valid way to
//!   undelete, which is what someone would try first.
//!
//! Only [`purge`] touches the filesystem, and only it is irreversible.

use anyhow::Result;
use sqlx::Row;

use crate::{AppState, library};

/// Default retention when `meta.trash_retention_days` is missing or unparseable.
const DEFAULT_RETENTION_DAYS: i64 = 30;

pub async fn retention_days(state: &AppState) -> i64 {
    state
        .db
        .setting("trash_retention_days", DEFAULT_RETENTION_DAYS)
        .await
}

/// Move frames to the trash.
///
/// Returns how many were actually moved, which is not necessarily how many were
/// asked for: an id that does not exist, or is already in the trash, is not an
/// error worth failing a bulk delete over.
pub async fn trash(state: &AppState, ids: &[i64]) -> Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    set_deleted(state, ids, true).await
}

/// Bring frames back out of the trash.
pub async fn restore(state: &AppState, ids: &[i64]) -> Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    // The project row a restored frame needs is recreated by the schema's
    // trigger, should it have been deleted in the meantime.
    set_deleted(state, ids, false).await
}

async fn set_deleted(state: &AppState, ids: &[i64], deleted: bool) -> Result<u64> {
    let placeholders = vec!["?"; ids.len()].join(",");
    let sql = if deleted {
        format!(
            "UPDATE frames SET deleted_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
             WHERE id IN ({placeholders}) AND deleted_at IS NULL"
        )
    } else {
        format!(
            "UPDATE frames SET deleted_at = NULL
             WHERE id IN ({placeholders}) AND deleted_at IS NOT NULL"
        )
    };
    let mut q = sqlx::query(&sql);
    for id in ids {
        q = q.bind(id);
    }
    Ok(q.execute(&state.db.write).await?.rows_affected())
}

/// Destroy frames for good: the file, the thumbnail and the row.
///
/// The row goes last. If the process dies between the file and the row, the
/// startup janitor sees a frame whose file is missing and can say so; the
/// reverse ordering would leave a file nothing in the database accounts for,
/// findable only by re-hashing the tree.
pub async fn purge(state: &AppState, ids: &[i64]) -> Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    let placeholders = vec!["?"; ids.len()].join(",");
    let sql = format!(
        "SELECT id, path, content_hash FROM frames
         WHERE id IN ({placeholders}) AND deleted_at IS NOT NULL"
    );
    let mut q = sqlx::query(&sql);
    for id in ids {
        q = q.bind(id);
    }
    let rows = q.fetch_all(&state.db.read).await?;

    let root = &state.config.library_root;
    let mut purged = 0u64;
    for row in &rows {
        let id: i64 = row.get(0);
        let path: String = row.get(1);
        let hash: String = row.get(2);

        // A file that is already gone is not a reason to keep the row.
        if let Err(e) = std::fs::remove_file(root.join(&path)) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(frame = id, path, error = %e, "could not delete frame file");
            }
        }
        let _ = std::fs::remove_file(root.join(library::thumb_path(&hash)));
        library::prune_empty_parents(root, &path);

        // Cascades frame_headers, frame_quality and the field suggestion.
        sqlx::query("DELETE FROM frames WHERE id = ?")
            .bind(id)
            .execute(&state.db.write)
            .await?;
        purged += 1;
    }
    Ok(purged)
}

/// Purge everything whose retention window has run out.
///
/// Run at startup and hourly thereafter. Deliberately re-reads the retention
/// every time rather than caching it, so changing the setting takes effect on
/// the next sweep instead of the next restart.
pub async fn purge_expired(state: &AppState) -> Result<u64> {
    let days = retention_days(state).await;
    // The cutoff is formatted exactly as `deleted_at` is stored: these are TEXT
    // timestamps compared lexicographically, so `datetime()`'s space-separated
    // output would be comparing a different string shape.
    let ids: Vec<i64> = sqlx::query_scalar(&format!(
        "SELECT id FROM frames
         WHERE deleted_at IS NOT NULL
           AND deleted_at < strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-{days} days')"
    ))
    .fetch_all(&state.db.read)
    .await?;

    let purged = purge(state, &ids).await?;
    if purged > 0 {
        tracing::info!(purged, days, "purged expired frames from the trash");
    }
    Ok(purged)
}
