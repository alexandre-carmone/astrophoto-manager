//! The HTTP API.
//!
//! Handlers stay thin: parse, delegate, serialize. Anything with a judgement
//! call in it lives in `astro_core` or in the resolve/matcher modules, where it
//! can be tested without an HTTP client.

use std::convert::Infallible;
use std::path::PathBuf;

use axum::extract::{Multipart, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::stream::Stream;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Column, Row, TypeInfo, ValueRef};
use tokio::io::AsyncWriteExt;

use crate::AppState;
use crate::error::{ApiError, ApiResult};
use crate::{calibratejob, export, identify, ingest, masterimport, matcher, stackjob, trash};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/frames", get(list_frames))
        .route(
            "/api/frames/:id",
            get(get_frame).patch(patch_frame).delete(trash_frame),
        )
        .route("/api/frames/trash", post(trash_frames))
        .route("/api/trash", get(list_trash))
        .route("/api/trash/restore", post(restore_frames))
        .route("/api/trash/purge", post(purge_frames))
        .route("/api/frames/:id/headers", get(frame_headers))
        .route("/api/frames/:id/calibration", get(frame_calibration))
        .route("/api/thumb/:hash", get(thumbnail))
        .route("/api/targets", get(list_targets))
        .route("/api/targets/:id/panels", get(list_panels))
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route(
            "/api/sessions/:id",
            get(get_session).patch(patch_session).delete(delete_session),
        )
        // Both static tails sit past `:id`, so neither is ambiguous with it.
        .route("/api/sessions/:id/export", get(export_session))
        .route("/api/sessions/:id/export/plan", get(export_session_plan))
        .route("/api/sites", get(list_sites).post(create_site))
        .route("/api/equipment", get(list_equipment))
        .route("/api/cameras/:id", axum::routing::patch(patch_camera))
        .route("/api/trains", get(list_trains))
        .route("/api/trains/:id", axum::routing::patch(patch_train))
        .route("/api/trains/:id/merge", post(merge_trains))
        .route(
            "/api/trains/:id/events",
            get(list_train_events).post(create_train_event),
        )
        .route("/api/train-events/:id", delete(delete_train_event))
        .route("/api/calibration/groups", get(list_calibration_groups))
        .route("/api/calibration/match", post(run_match))
        .route("/api/calibration/coverage", get(coverage))
        .route("/api/calibration/candidates", get(list_candidates))
        .route("/api/calibration/assign", post(assign_calibration))
        .route("/api/calibration/unpin", post(unpin_calibration))
        .route("/api/calibration/stack", post(start_stack))
        .route("/api/calibration/stack/preview", post(preview_stack))
        .route("/api/calibration/masters", get(list_masters))
        // Static segments before `:id`, and both are POST-free on the `:id`
        // route, so there is no ambiguity for the router to resolve.
        .route("/api/calibration/masters/import", post(import_master))
        .route(
            "/api/calibration/masters/import-path",
            post(import_master_path),
        )
        .route(
            "/api/calibration/masters/:id",
            axum::routing::patch(patch_master).delete(delete_master),
        )
        .route("/api/calibration/masters/:id/file", get(master_file))
        .route("/api/calibration/masters/:id/copy", post(copy_master))
        .route("/api/calibrate", post(start_calibrate))
        .route("/api/calibrate/preview", post(preview_calibrate))
        .route("/api/calibrated", get(list_calibrated))
        .route("/api/calibrated/:id", delete(delete_calibrated))
        .route("/api/calibrated/:id/file", get(calibrated_file))
        .route("/api/ingest/scan", post(start_scan))
        .route("/api/ingest/upload", post(upload))
        .route("/api/ingest/jobs", get(list_jobs))
        .route("/api/ingest/:id", get(get_job).delete(cancel_job))
        .route("/api/ingest/:id/confirm", post(confirm_held))
        .route("/api/ingest/:id/discard", post(discard_held))
        .route("/api/ingest/:id/items", get(job_items))
        .route("/api/ingest/:id/events", get(job_events))
        .route("/api/stats/integration", get(integration))
        .route("/api/stats/overview", get(overview))
        .route("/api/review", get(review_queue))
        .route("/api/suggestions", get(list_suggestions))
        .route("/api/suggestions/accept", post(accept_suggestion))
        .route("/api/suggestions/reject", post(reject_suggestion))
        .route("/api/suggestions/rescan", post(rescan_suggestions))
        .route("/api/frames/solve", post(solve_frames))
        .route("/api/catalog/search", get(search_catalog))
}

async fn health() -> Json<Value> {
    Json(json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") }))
}

// ── Row → JSON ───────────────────────────────────────────────────────────────

/// Convert a dynamic sqlx row to a JSON object.
///
/// The frame table is wide and the frontend consumes it as a map, so hand-typing
/// a struct per query would be a large amount of code whose only job is to be
/// kept in sync with the schema.
pub(crate) fn row_to_json(row: &sqlx::sqlite::SqliteRow) -> Value {
    let mut map = serde_json::Map::new();
    for (i, col) in row.columns().iter().enumerate() {
        let name = col.name().to_string();
        let value = if row.try_get_raw(i).map(|v| v.is_null()).unwrap_or(true) {
            Value::Null
        } else {
            match col.type_info().name() {
                "INTEGER" | "BIGINT" | "INT8" => row
                    .try_get::<i64, _>(i)
                    .map(Value::from)
                    .unwrap_or(Value::Null),
                "REAL" | "DOUBLE" | "FLOAT" => row
                    .try_get::<f64, _>(i)
                    .map(Value::from)
                    .unwrap_or(Value::Null),
                "BLOB" => Value::Null,
                _ => row
                    .try_get::<String, _>(i)
                    .map(Value::from)
                    // SQLite columns are dynamically typed; a numeric value in a
                    // TEXT-declared column is common, so fall back rather than
                    // dropping the field.
                    .or_else(|_| row.try_get::<i64, _>(i).map(Value::from))
                    .or_else(|_| row.try_get::<f64, _>(i).map(Value::from))
                    .unwrap_or(Value::Null),
            }
        };
        map.insert(name, value);
    }
    Value::Object(map)
}

fn rows_to_json(rows: Vec<sqlx::sqlite::SqliteRow>) -> Vec<Value> {
    rows.iter().map(row_to_json).collect()
}

// ── Frames ───────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct FrameQuery {
    pub frame_type: Option<String>,
    pub target_id: Option<i64>,
    pub panel_id: Option<i64>,
    pub session_id: Option<i64>,
    pub optical_train_id: Option<i64>,
    pub filter_id: Option<i64>,
    pub camera_id: Option<i64>,
    pub date_from: Option<String>,
    pub date_to: Option<String>,
    pub bortle_max: Option<i64>,
    pub rating_min: Option<i64>,
    pub hfr_max: Option<f64>,
    pub eccentricity_max: Option<f64>,
    pub include_rejected: Option<bool>,
    pub needs_review: Option<bool>,
    pub search: Option<String>,
    pub sort: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Serialize)]
struct FrameList {
    frames: Vec<Value>,
    total: i64,
    limit: i64,
    offset: i64,
}

async fn list_frames(
    State(state): State<AppState>,
    Query(q): Query<FrameQuery>,
) -> ApiResult<Json<FrameList>> {
    // Filters are assembled as SQL fragments with bound parameters — the
    // fragments are compile-time constants, the values are never interpolated.
    let mut where_parts: Vec<String> = Vec::new();
    let mut binds: Vec<Value> = Vec::new();

    macro_rules! filter {
        ($opt:expr, $sql:expr) => {
            if let Some(v) = $opt {
                where_parts.push($sql.to_string());
                binds.push(json!(v));
            }
        };
    }

    filter!(&q.frame_type, "frame_type = ?");
    filter!(q.target_id, "target_id = ?");
    filter!(q.panel_id, "panel_id = ?");
    filter!(q.session_id, "session_id = ?");
    filter!(q.optical_train_id, "optical_train_id = ?");
    filter!(q.filter_id, "filter_id = ?");
    filter!(q.camera_id, "camera_id = ?");
    filter!(&q.date_from, "date_obs_utc >= ?");
    filter!(&q.date_to, "date_obs_utc <= ?");
    filter!(q.bortle_max, "effective_bortle <= ?");
    filter!(q.rating_min, "rating >= ?");
    filter!(q.hfr_max, "hfr_px <= ?");
    filter!(q.eccentricity_max, "eccentricity <= ?");

    if !q.include_rejected.unwrap_or(false) {
        where_parts.push("is_rejected = 0".into());
    }
    if q.needs_review.unwrap_or(false) {
        where_parts.push("needs_review = 1".into());
    }
    if let Some(search) = &q.search {
        where_parts.push("(target_name LIKE ? OR object_text LIKE ? OR path LIKE ?)".into());
        let pattern = format!("%{search}%");
        binds.push(json!(pattern.clone()));
        binds.push(json!(pattern.clone()));
        binds.push(json!(pattern));
    }

    let where_sql = if where_parts.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", where_parts.join(" AND "))
    };

    // Sorting comes from a fixed allowlist, never from the raw query string.
    let order = match q.sort.as_deref() {
        Some("date_asc") => "date_obs_utc ASC",
        Some("hfr") => "hfr_px ASC NULLS LAST",
        Some("eccentricity") => "eccentricity ASC NULLS LAST",
        Some("rating") => "rating DESC NULLS LAST, date_obs_utc DESC",
        Some("exposure") => "exposure_s DESC",
        // Groups a night together and keeps it in shooting order inside, which
        // is how a session is actually read.
        Some("session") => "session_id DESC, date_obs_utc ASC",
        _ => "date_obs_utc DESC",
    };

    let limit = q.limit.unwrap_or(200).clamp(1, 1000);
    let offset = q.offset.unwrap_or(0).max(0);

    let count_sql = format!("SELECT COUNT(*) FROM v_frames_full {where_sql}");
    let mut count_query = sqlx::query_scalar::<_, i64>(&count_sql);
    for b in &binds {
        count_query = bind_json(count_query, b);
    }
    let total = count_query.fetch_one(&state.db.read).await?;

    // The calibrated flag is added here rather than to `v_frames_full`: the view
    // has been rewritten wholesale by two migrations already, and a third
    // rewrite for one boolean the rest of the API does not read is cost with no
    // user.
    let sql = format!(
        "SELECT *, EXISTS (SELECT 1 FROM calibrated_frames cf
                            WHERE cf.source_frame_id = v_frames_full.id
                              AND cf.is_superseded = 0) AS is_calibrated
         FROM v_frames_full {where_sql} ORDER BY {order} LIMIT ? OFFSET ?"
    );
    let mut query = sqlx::query(&sql);
    for b in &binds {
        query = bind_json_row(query, b);
    }
    let rows = query
        .bind(limit)
        .bind(offset)
        .fetch_all(&state.db.read)
        .await?;

    Ok(Json(FrameList {
        frames: rows_to_json(rows),
        total,
        limit,
        offset,
    }))
}

fn bind_json<'a>(
    q: sqlx::query::QueryScalar<'a, sqlx::Sqlite, i64, sqlx::sqlite::SqliteArguments<'a>>,
    v: &'a Value,
) -> sqlx::query::QueryScalar<'a, sqlx::Sqlite, i64, sqlx::sqlite::SqliteArguments<'a>> {
    match v {
        Value::Number(n) if n.is_i64() => q.bind(n.as_i64().unwrap()),
        Value::Number(n) => q.bind(n.as_f64().unwrap()),
        Value::Bool(b) => q.bind(*b as i64),
        _ => q.bind(v.as_str().unwrap_or("").to_string()),
    }
}

fn bind_json_row<'a>(
    q: sqlx::query::Query<'a, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'a>>,
    v: &'a Value,
) -> sqlx::query::Query<'a, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'a>> {
    match v {
        Value::Number(n) if n.is_i64() => q.bind(n.as_i64().unwrap()),
        Value::Number(n) => q.bind(n.as_f64().unwrap()),
        Value::Bool(b) => q.bind(*b as i64),
        _ => q.bind(v.as_str().unwrap_or("").to_string()),
    }
}

async fn get_frame(State(state): State<AppState>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let row = sqlx::query(
        "SELECT *,
                (SELECT id FROM calibrated_frames cf
                  WHERE cf.source_frame_id = v_frames_full.id AND cf.is_superseded = 0)
                  AS calibrated_id
         FROM v_frames_full WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&state.db.read)
    .await?
    .ok_or_else(|| ApiError::not_found("frame"))?;
    Ok(Json(row_to_json(&row)))
}

#[derive(Debug, Deserialize)]
pub struct FramePatch {
    pub rating: Option<i64>,
    pub is_rejected: Option<bool>,
    pub reject_reason: Option<String>,
    pub target_id: Option<i64>,
    pub panel_id: Option<i64>,
    pub filter_id: Option<i64>,
    pub optical_train_id: Option<i64>,
    /// Move this frame into another session. The one correction the old import
    /// overrides could not make without re-importing the file.
    pub session_id: Option<i64>,
    pub needs_review: Option<bool>,
}

/// Edit a frame's classification or curation.
///
/// Any change here sets `user_locked`, so a later re-detection pass cannot
/// silently undo a deliberate correction.
async fn patch_frame(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(p): Json<FramePatch>,
) -> ApiResult<Json<Value>> {
    let mut tx = state.db.write.begin().await?;

    macro_rules! set {
        ($opt:expr, $sql:expr) => {
            if let Some(v) = $opt {
                sqlx::query(concat!("UPDATE frames SET ", $sql, " WHERE id = ?"))
                    .bind(v)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
        };
    }

    set!(p.rating, "rating = ?");
    set!(p.is_rejected.map(|v| v as i64), "is_rejected = ?");
    set!(p.reject_reason, "reject_reason = ?");
    set!(p.target_id, "target_id = ?");
    set!(p.panel_id, "panel_id = ?");
    set!(p.filter_id, "filter_id = ?");
    set!(p.optical_train_id, "optical_train_id = ?");
    set!(p.session_id, "session_id = ?");
    set!(p.needs_review.map(|v| v as i64), "needs_review = ?");

    let classification_changed = p.target_id.is_some()
        || p.panel_id.is_some()
        || p.filter_id.is_some()
        || p.optical_train_id.is_some()
        || p.session_id.is_some();
    if classification_changed {
        sqlx::query("UPDATE frames SET user_locked = 1, needs_review = 0 WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;

    if classification_changed {
        // The canonical path is derived from exactly these fields, so the file
        // has to follow them.
        relocate_frame(&state, id)
            .await
            .map_err(ApiError::Internal)?;
        // What a frame may be calibrated with depends on its session, filter and
        // train, so a correction to any of them invalidates its assignments.
        matcher::run(&state.db, None)
            .await
            .map_err(ApiError::Internal)?;
    }

    let row = sqlx::query("SELECT * FROM v_frames_full WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.db.read)
        .await?
        .ok_or_else(|| ApiError::not_found("frame"))?;
    Ok(Json(row_to_json(&row)))
}

/// Re-file a frame under the path its current classification implies.
///
/// A failure here is deliberately not fatal to the edit: the correction the user
/// made is still right, and a frame whose row and file disagree is a smaller
/// problem than refusing to record the correction at all. It is logged and the
/// row keeps pointing at wherever the file actually is.
///
/// Shared with `identify::accept`, which changes exactly the same fields and so
/// owes the file the same move.
pub(crate) async fn relocate_frame(state: &AppState, id: i64) -> anyhow::Result<()> {
    let Some(row) = sqlx::query("SELECT * FROM v_frames_full WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.db.read)
        .await?
    else {
        return Ok(());
    };

    let old_path: String = row.get("path");
    let frame_type = match row
        .get::<String, _>("frame_type")
        .parse::<astro_core::model::FrameType>()
    {
        Ok(t) => t,
        Err(_) => return Ok(()),
    };

    let parts = crate::library::PathParts {
        frame_type,
        target: row.try_get("target_name").ok(),
        panel_index: row.try_get("panel_index").ok(),
        session_id: row.try_get("session_id").ok(),
        train: row.try_get("train_name").ok(),
        filter: row.try_get("filter_name").ok(),
        camera: row.get("camera_name"),
        bin_x: row.get("bin_x"),
        bin_y: row.get("bin_y"),
        gain: row.try_get("gain").ok(),
        offset_adu: row.try_get("offset_adu").ok(),
        readout_mode: row.try_get("readout_mode").ok(),
        exposure_s: row.get("exposure_s"),
        set_temp_c: row.try_get("set_temp_c").ok(),
        date_obs_utc: row.get("date_obs_utc"),
        content_hash: row.get("content_hash"),
    };
    let new_path = crate::library::frame_path(&parts);

    match crate::library::relocate(&state.config.library_root, &old_path, &new_path) {
        Ok(true) => {
            sqlx::query("UPDATE frames SET path = ? WHERE id = ?")
                .bind(new_path.to_string_lossy().to_string())
                .bind(id)
                .execute(&state.db.write)
                .await?;
            tracing::debug!(frame = id, to = %new_path.display(), "re-filed after edit");
        }
        Ok(false) => {}
        Err(e) => tracing::warn!(frame = id, error = %e, "could not re-file frame after edit"),
    }
    Ok(())
}

// ── Trash ────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct FrameIds {
    #[serde(default)]
    pub ids: Vec<i64>,
    /// Purge only: act on the whole trash rather than a list. Explicit rather
    /// than implied by an empty list, so a client bug that sends `[]` empties
    /// nothing instead of everything.
    #[serde(default)]
    pub all: bool,
}

async fn trash_frame(State(state): State<AppState>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let moved = trash::trash(&state, &[id])
        .await
        .map_err(ApiError::Internal)?;
    if moved == 0 {
        return Err(ApiError::not_found("frame"));
    }
    Ok(Json(json!({
        "trashed": moved,
        "retention_days": trash::retention_days(&state).await,
    })))
}

async fn trash_frames(
    State(state): State<AppState>,
    Json(body): Json<FrameIds>,
) -> ApiResult<Json<Value>> {
    let moved = trash::trash(&state, &body.ids)
        .await
        .map_err(ApiError::Internal)?;
    Ok(Json(json!({
        "trashed": moved,
        "retention_days": trash::retention_days(&state).await,
    })))
}

/// What is in the trash, soonest to expire first — the order in which you would
/// want to notice something you did not mean to delete.
async fn list_trash(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let days = trash::retention_days(&state).await;
    let rows = sqlx::query(&format!(
        "SELECT f.id, f.frame_type, f.path, f.content_hash, f.date_obs_utc, f.exposure_s,
                f.file_size, f.deleted_at, f.thumb_state, f.session_id,
                t.name AS target_name, fi.name AS filter_name, c.name AS camera_name,
                s.name AS session_name, s.night_of,
                CAST(julianday(f.deleted_at, '+{days} days') - julianday('now') AS INTEGER)
                    AS days_remaining
         FROM frames f
         JOIN      cameras  c  ON c.id  = f.camera_id
         LEFT JOIN targets  t  ON t.id  = f.target_id
         LEFT JOIN filters  fi ON fi.id = f.filter_id
         LEFT JOIN sessions s  ON s.id  = f.session_id
         WHERE f.deleted_at IS NOT NULL
         ORDER BY f.deleted_at ASC"
    ))
    .fetch_all(&state.db.read)
    .await?;
    Ok(Json(json!({
        "frames": rows_to_json(rows),
        "retention_days": days,
    })))
}

async fn restore_frames(
    State(state): State<AppState>,
    Json(body): Json<FrameIds>,
) -> ApiResult<Json<Value>> {
    let restored = trash::restore(&state, &body.ids)
        .await
        .map_err(ApiError::Internal)?;
    Ok(Json(json!({ "restored": restored })))
}

/// Destroy trashed frames now instead of waiting out the retention window.
async fn purge_frames(
    State(state): State<AppState>,
    Json(body): Json<FrameIds>,
) -> ApiResult<Json<Value>> {
    let ids = if body.all {
        sqlx::query_scalar("SELECT id FROM frames WHERE deleted_at IS NOT NULL")
            .fetch_all(&state.db.read)
            .await?
    } else {
        body.ids
    };
    let purged = trash::purge(&state, &ids)
        .await
        .map_err(ApiError::Internal)?;
    Ok(Json(json!({ "purged": purged })))
}

async fn frame_headers(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Vec<Value>>> {
    let rows = sqlx::query(
        "SELECT card_index, keyword, value, comment FROM frame_headers
         WHERE frame_id = ? ORDER BY hdu, card_index",
    )
    .bind(id)
    .fetch_all(&state.db.read)
    .await?;
    Ok(Json(rows_to_json(rows)))
}

/// What calibration this frame is matched to, and why.
async fn frame_calibration(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Vec<Value>>> {
    let rows = sqlx::query(
        "SELECT a.role, a.score, a.reasons_json, a.is_pinned, a.is_manual, a.matched_at,
                a.master_id, a.group_id,
                m.name AS master_name, m.path AS master_path,
                g.frame_count AS group_frame_count, g.exposure_s AS group_exposure_s,
                g.set_temp_c AS group_set_temp_c, g.first_obs_utc AS group_first_obs
         FROM calibration_assignments a
         LEFT JOIN calibration_masters m ON m.id = a.master_id
         LEFT JOIN calibration_groups  g ON g.id = a.group_id
         WHERE a.light_frame_id = ?
         ORDER BY a.role",
    )
    .bind(id)
    .fetch_all(&state.db.read)
    .await?;

    // reasons_json is stored as text; unwrap it so the client gets structure
    // rather than a string it has to parse again.
    let out = rows
        .iter()
        .map(|r| {
            let mut v = row_to_json(r);
            if let Some(raw) = v.get("reasons_json").and_then(|x| x.as_str()) {
                if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
                    v["reasons"] = parsed;
                }
            }
            v
        })
        .collect();
    Ok(Json(out))
}

async fn thumbnail(
    State(state): State<AppState>,
    Path(hash): Path<String>,
) -> Result<axum::response::Response, ApiError> {
    // The hash is used to build a path, so it must be validated as pure hex
    // before it touches the filesystem — never trust a path segment.
    if hash.len() < 8 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(ApiError::bad_request("malformed thumbnail id"));
    }
    let relative = crate::library::thumb_path(&hash);
    let absolute = state.config.library_root.join(relative);
    let bytes = tokio::fs::read(&absolute)
        .await
        .map_err(|_| ApiError::not_found("thumbnail"))?;

    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/jpeg"),
            // Thumbnails are keyed by content hash, so they are immutable.
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        bytes,
    )
        .into_response())
}

// ── Targets, sessions, sites ─────────────────────────────────────────────────

async fn list_targets(State(state): State<AppState>) -> ApiResult<Json<Vec<Value>>> {
    let rows = sqlx::query(
        "SELECT t.*,
                (SELECT COUNT(*) FROM mosaic_panels p WHERE p.target_id = t.id) AS panel_count,
                (SELECT COUNT(*) FROM frames f
                   WHERE f.target_id = t.id AND f.frame_type='light' AND f.deleted_at IS NULL) AS light_count,
                (SELECT COALESCE(SUM(f.exposure_s),0) FROM frames f
                   WHERE f.target_id = t.id AND f.frame_type='light' AND f.is_rejected = 0
                     AND f.deleted_at IS NULL) AS total_exposure_s,
                (SELECT MAX(f.date_obs_utc) FROM frames f
                   WHERE f.target_id = t.id AND f.deleted_at IS NULL) AS last_obs_utc
         FROM targets t ORDER BY t.name",
    )
    .fetch_all(&state.db.read)
    .await?;
    Ok(Json(rows_to_json(rows)))
}

async fn list_panels(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Vec<Value>>> {
    let rows = sqlx::query(
        "SELECT p.*,
                (SELECT COUNT(*) FROM frames f
                   WHERE f.panel_id = p.id AND f.deleted_at IS NULL) AS frame_count,
                (SELECT COALESCE(SUM(f.exposure_s),0) FROM frames f
                   WHERE f.panel_id = p.id AND f.is_rejected = 0
                     AND f.deleted_at IS NULL) AS total_exposure_s
         FROM mosaic_panels p WHERE p.target_id = ? ORDER BY p.panel_index",
    )
    .bind(id)
    .fetch_all(&state.db.read)
    .await?;
    Ok(Json(rows_to_json(rows)))
}

/// The columns every session listing carries beyond the row itself.
///
/// A session created empty knows nothing about itself; what it *is* comes from
/// the frames added to it. `effective_night_of` is the heart of that — the date
/// you typed if you typed one, otherwise the date the files imply — and it is
/// what the UI shows and sorts on.
const SESSION_DERIVED: &str = "
    si.name AS site_name,
    COALESCE(s.bortle, si.bortle) AS effective_bortle,
    COALESCE(s.night_of, (SELECT MIN(date(f.date_obs_utc)) FROM frames f
                          WHERE f.session_id = s.id AND f.deleted_at IS NULL))
        AS effective_night_of,
    (SELECT MIN(f.date_obs_utc) FROM frames f
     WHERE f.session_id = s.id AND f.deleted_at IS NULL) AS first_obs_utc,
    (SELECT MAX(f.date_obs_utc) FROM frames f
     WHERE f.session_id = s.id AND f.deleted_at IS NULL) AS last_obs_utc,
    (SELECT COUNT(DISTINCT f.optical_train_id) FROM frames f
     WHERE f.session_id = s.id AND f.deleted_at IS NULL
       AND f.optical_train_id IS NOT NULL) AS train_count,
    (SELECT COUNT(*) FROM frames f
     WHERE f.session_id = s.id AND f.deleted_at IS NULL) AS frame_count,
    (SELECT COUNT(*) FROM frames f
     WHERE f.session_id = s.id AND f.deleted_at IS NULL AND f.frame_type='light') AS light_count,
    (SELECT COUNT(*) FROM frames f
     WHERE f.session_id = s.id AND f.deleted_at IS NULL AND f.frame_type='dark') AS dark_count,
    (SELECT COUNT(*) FROM frames f
     WHERE f.session_id = s.id AND f.deleted_at IS NULL AND f.frame_type='flat') AS flat_count,
    (SELECT COUNT(*) FROM frames f
     WHERE f.session_id = s.id AND f.deleted_at IS NULL AND f.frame_type='bias') AS bias_count,
    (SELECT COUNT(*) FROM frames f
     WHERE f.session_id = s.id AND f.deleted_at IS NULL AND f.frame_type='darkflat') AS darkflat_count,
    (SELECT COALESCE(SUM(f.exposure_s),0) FROM frames f
     WHERE f.session_id = s.id AND f.deleted_at IS NULL
       AND f.frame_type='light' AND f.is_rejected = 0) AS kept_exposure_s,
    -- Masters are not frames and have no `deleted_at`; a retired one is still
    -- held by the session and still blocks deleting it, so it counts here.
    (SELECT COUNT(*) FROM calibration_masters m
     WHERE m.session_id = s.id) AS master_count
";

async fn list_sessions(State(state): State<AppState>) -> ApiResult<Json<Vec<Value>>> {
    // Newest-created first: the session you are working in is the one you just
    // made, which is not necessarily the most recent night.
    //
    // LEFT JOIN, because a session created before you have said where you were
    // has no site.
    let rows = sqlx::query(&format!(
        "SELECT s.*, {SESSION_DERIVED}
         FROM sessions s LEFT JOIN sites si ON si.id = s.site_id
         ORDER BY s.created_at DESC, s.id DESC"
    ))
    .fetch_all(&state.db.read)
    .await?;
    Ok(Json(rows_to_json(rows)))
}

/// One session, with the facts its frames imply rather than only what it stores.
async fn get_session(State(state): State<AppState>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let row = sqlx::query(&format!(
        "SELECT s.*, {SESSION_DERIVED}
         FROM sessions s LEFT JOIN sites si ON si.id = s.site_id
         WHERE s.id = ?"
    ))
    .bind(id)
    .fetch_optional(&state.db.read)
    .await?
    .ok_or_else(|| ApiError::not_found("session"))?;
    let mut session = row_to_json(&row);

    // Trains and targets are lists, not counts: a session legitimately holds
    // more than one of each, and seeing which is how you notice you dropped the
    // wrong folder in.
    let trains = sqlx::query(
        "SELECT DISTINCT ot.id, ot.name FROM frames f
         JOIN optical_trains ot ON ot.id = f.optical_train_id
         WHERE f.session_id = ? AND f.deleted_at IS NULL
         ORDER BY ot.name",
    )
    .bind(id)
    .fetch_all(&state.db.read)
    .await?;
    let targets = sqlx::query(
        "SELECT t.id, t.name, COUNT(*) AS frame_count,
                COALESCE(SUM(f.exposure_s),0) AS total_exposure_s
         FROM frames f JOIN targets t ON t.id = f.target_id
         WHERE f.session_id = ? AND f.deleted_at IS NULL
         GROUP BY t.id ORDER BY t.name",
    )
    .bind(id)
    .fetch_all(&state.db.read)
    .await?;

    // Masters the session owns. Unlike frames these are not counted anywhere in
    // `SESSION_DERIVED`, because a session usually has a handful and each one is
    // worth naming: which flat, from which train, built by what.
    let masters = sqlx::query(
        "SELECT m.id, m.master_type, m.name, m.built_by, m.exposure_s, m.set_temp_c,
                m.bin_x, m.bin_y, m.source_frame_count, m.is_bias_subtracted,
                m.is_scalable, m.is_retired, m.content_hash, m.created_at,
                m.obs_start_utc, m.width_px, m.height_px, m.copied_from_master_id,
                c.name AS camera_name, f.name AS filter_name, t.name AS train_name,
                (SELECT COUNT(*) FROM calibrated_frame_masters cm
                  WHERE cm.master_id = m.id) AS used_by_count
         FROM calibration_masters m
         JOIN      cameras        c ON c.id = m.camera_id
         LEFT JOIN filters        f ON f.id = m.filter_id
         LEFT JOIN optical_trains t ON t.id = m.optical_train_id
         WHERE m.session_id = ?
         ORDER BY m.is_retired, m.master_type, m.created_at DESC",
    )
    .bind(id)
    .fetch_all(&state.db.read)
    .await?;

    if let Some(obj) = session.as_object_mut() {
        obj.insert("trains".into(), Value::Array(rows_to_json(trains)));
        obj.insert("targets".into(), Value::Array(rows_to_json(targets)));
        obj.insert("masters".into(), Value::Array(rows_to_json(masters)));
    }
    Ok(Json(session))
}

#[derive(Debug, Default, Deserialize)]
pub struct SessionPatch {
    pub name: Option<String>,
    pub night_of: Option<String>,
    pub bortle: Option<i64>,
    pub sqm: Option<f64>,
    pub seeing_arcsec: Option<f64>,
    pub transparency: Option<i64>,
    pub moon_illumination: Option<f64>,
    pub weather_notes: Option<String>,
    pub notes: Option<String>,
    pub site_id: Option<i64>,
    pub is_confirmed: Option<bool>,
}

/// A field the user cleared is a field with no value, not a field holding "".
fn blank_to_null(v: String) -> Option<String> {
    let trimmed = v.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

async fn patch_session(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(p): Json<SessionPatch>,
) -> ApiResult<Json<Value>> {
    macro_rules! set {
        ($opt:expr, $sql:expr) => {
            if let Some(v) = $opt {
                sqlx::query(concat!("UPDATE sessions SET ", $sql, " WHERE id = ?"))
                    .bind(v)
                    .bind(id)
                    .execute(&state.db.write)
                    .await?;
            }
        };
    }
    // The edit form always sends every text field, so "I cleared this box"
    // arrives as an empty string. Storing it verbatim would make the session
    // claim a night that is no night at all, and every frame would then disagree
    // with it; blank means "no value", so it is stored as one.
    set!(p.name.map(blank_to_null), "name = ?");
    set!(p.night_of.map(blank_to_null), "night_of = ?");
    set!(p.bortle, "bortle = ?");
    set!(p.sqm, "sqm = ?");
    set!(p.seeing_arcsec, "seeing_arcsec = ?");
    set!(p.transparency, "transparency = ?");
    set!(p.moon_illumination, "moon_illumination = ?");
    set!(p.weather_notes, "weather_notes = ?");
    set!(p.notes, "notes = ?");
    set!(p.site_id, "site_id = ?");
    set!(p.is_confirmed.map(|v| v as i64), "is_confirmed = ?");

    // Nothing on disk moves: the session directory is its id, so its night, its
    // site and its name are all free to be corrected.
    let row = sqlx::query("SELECT * FROM sessions WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.db.read)
        .await?
        .ok_or_else(|| ApiError::not_found("session"))?;
    Ok(Json(row_to_json(&row)))
}

/// Everything optional, including the body itself.
///
/// Creating a session is the first thing you do, before you necessarily know
/// anything: the night, the site and even the name are all things the frames you
/// add can supply, or that you can fill in later.
#[derive(Debug, Default, Deserialize)]
pub struct NewSession {
    pub name: Option<String>,
    pub night_of: Option<String>,
    pub site_id: Option<i64>,
    pub notes: Option<String>,
}

async fn create_session(
    State(state): State<AppState>,
    body: Option<Json<NewSession>>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let s = body.map(|Json(s)| s).unwrap_or_default();

    // `auto_key` stays NULL: this session is yours, so no later scan can decide
    // it is the obvious home for some night's frames and pour them in.
    let row = sqlx::query(
        "INSERT INTO sessions (name, night_of, site_id, notes, is_confirmed)
         VALUES (?, ?, ?, ?, 1) RETURNING *",
    )
    .bind(s.name.and_then(blank_to_null))
    .bind(s.night_of.and_then(blank_to_null))
    .bind(s.site_id)
    .bind(s.notes.and_then(blank_to_null))
    .fetch_one(&state.db.write)
    .await?;
    Ok((StatusCode::CREATED, Json(row_to_json(&row))))
}

/// Delete a session, but only once it is empty.
///
/// Deleting a session that still holds frames would either destroy them or
/// silently unassign them, and both are worse than being told to deal with them
/// first. The refusal names the counts so it is actionable rather than merely a
/// "no".
async fn delete_session(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    sqlx::query("SELECT id FROM sessions WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.db.read)
        .await?
        .ok_or_else(|| ApiError::not_found("session"))?;

    let frames: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM frames WHERE session_id = ? AND deleted_at IS NULL",
    )
    .bind(id)
    .fetch_one(&state.db.read)
    .await?;
    let groups: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM calibration_groups WHERE session_id = ?")
            .bind(id)
            .fetch_one(&state.db.read)
            .await?;

    // `calibration_masters.session_id` declares no ON DELETE action, so a
    // session holding one cannot be deleted at all — SQLite would refuse with a
    // bare constraint violation. Counting them here turns that into the same
    // actionable sentence the frames get.
    let masters: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM calibration_masters WHERE session_id = ?")
            .bind(id)
            .fetch_one(&state.db.read)
            .await?;

    if frames > 0 || groups > 0 || masters > 0 {
        let mut parts = Vec::new();
        if frames > 0 {
            parts.push(format!(
                "{frames} frame{}",
                if frames == 1 { "" } else { "s" }
            ));
        }
        if groups > 0 {
            parts.push(format!(
                "{groups} calibration group{}",
                if groups == 1 { "" } else { "s" }
            ));
        }
        if masters > 0 {
            parts.push(format!(
                "{masters} master{}",
                if masters == 1 { "" } else { "s" }
            ));
        }
        return Err(ApiError::Conflict(format!(
            "this session still holds {}; move or delete them first",
            parts.join(" and ")
        )));
    }

    sqlx::query("DELETE FROM sessions WHERE id = ?")
        .bind(id)
        .execute(&state.db.write)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The whole session as one ZIP, streamed.
///
/// See [`crate::export`] for why the planning and the sending are two steps: the
/// response starts before the first file is read, so everything that deserves a
/// status code has to be settled before then.
async fn export_session(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(opts): Query<export::Options>,
) -> Result<axum::response::Response, ApiError> {
    let plan = export::plan(&state, id, opts).await?;
    Ok(export::respond(plan))
}

/// What that download would be, without starting it.
///
/// A session export is routinely tens of gigabytes; being told the size first is
/// the difference between a decision and a surprise.
async fn export_session_plan(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(opts): Query<export::Options>,
) -> ApiResult<Json<Value>> {
    Ok(Json(export::plan(&state, id, opts).await?.summary()))
}

async fn list_sites(State(state): State<AppState>) -> ApiResult<Json<Vec<Value>>> {
    let rows = sqlx::query("SELECT * FROM sites ORDER BY name")
        .fetch_all(&state.db.read)
        .await?;
    Ok(Json(rows_to_json(rows)))
}

#[derive(Debug, Deserialize)]
pub struct NewSite {
    pub name: String,
    pub latitude_deg: Option<f64>,
    pub longitude_deg: Option<f64>,
    pub elevation_m: Option<f64>,
    pub timezone: Option<String>,
    pub bortle: Option<i64>,
    pub sqm: Option<f64>,
    pub notes: Option<String>,
}

async fn create_site(
    State(state): State<AppState>,
    Json(s): Json<NewSite>,
) -> ApiResult<Json<Value>> {
    let row = sqlx::query(
        "INSERT INTO sites (name, latitude_deg, longitude_deg, elevation_m, timezone, bortle, sqm, notes)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(name) DO UPDATE SET
            latitude_deg = excluded.latitude_deg, longitude_deg = excluded.longitude_deg,
            elevation_m = excluded.elevation_m, timezone = excluded.timezone,
            bortle = excluded.bortle, sqm = excluded.sqm, notes = excluded.notes
         RETURNING *",
    )
    .bind(&s.name)
    .bind(s.latitude_deg)
    .bind(s.longitude_deg)
    .bind(s.elevation_m)
    .bind(s.timezone.as_deref().unwrap_or("UTC"))
    .bind(s.bortle)
    .bind(s.sqm)
    .bind(&s.notes)
    .fetch_one(&state.db.write)
    .await?;
    Ok(Json(row_to_json(&row)))
}

// ── Equipment and trains ─────────────────────────────────────────────────────

async fn list_equipment(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let cameras = sqlx::query("SELECT * FROM cameras ORDER BY name")
        .fetch_all(&state.db.read)
        .await?;
    let telescopes = sqlx::query("SELECT * FROM telescopes ORDER BY name")
        .fetch_all(&state.db.read)
        .await?;
    let mounts = sqlx::query("SELECT * FROM mounts ORDER BY name")
        .fetch_all(&state.db.read)
        .await?;
    let filters = sqlx::query("SELECT * FROM filters ORDER BY name")
        .fetch_all(&state.db.read)
        .await?;
    let wheels = sqlx::query("SELECT * FROM filter_wheels ORDER BY name")
        .fetch_all(&state.db.read)
        .await?;
    let correctors = sqlx::query("SELECT * FROM correctors ORDER BY name")
        .fetch_all(&state.db.read)
        .await?;

    Ok(Json(json!({
        "cameras": rows_to_json(cameras),
        "telescopes": rows_to_json(telescopes),
        "mounts": rows_to_json(mounts),
        "filters": rows_to_json(filters),
        "filter_wheels": rows_to_json(wheels),
        "correctors": rows_to_json(correctors),
    })))
}

#[derive(Debug, Deserialize)]
pub struct CameraPatch {
    pub name: Option<String>,
    pub is_cooled: Option<bool>,
    pub has_amp_glow: Option<bool>,
    pub is_color: Option<bool>,
    pub bayer_pattern: Option<String>,
    pub pixel_size_um_x: Option<f64>,
    pub full_well_adu: Option<f64>,
    pub bit_depth: Option<i64>,
    pub dark_max_age_days: Option<i64>,
    pub role: Option<String>,
    pub is_confirmed: Option<bool>,
    pub notes: Option<String>,
}

/// Edit a camera.
///
/// Changing `is_cooled` re-files every one of that camera's dark groups: a
/// cooled camera's darks live in one reusable group, an uncooled camera's are
/// partitioned per session. Getting this wrong is the difference between reusing
/// a dark library and silently subtracting a July dark from a January light, so
/// the change is applied to existing data rather than only to future imports.
async fn patch_camera(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(p): Json<CameraPatch>,
) -> ApiResult<Json<Value>> {
    let previously_cooled: i64 = sqlx::query_scalar("SELECT is_cooled FROM cameras WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.db.read)
        .await?
        .ok_or_else(|| ApiError::not_found("camera"))?;

    macro_rules! set {
        ($opt:expr, $sql:expr) => {
            if let Some(v) = $opt {
                sqlx::query(concat!("UPDATE cameras SET ", $sql, " WHERE id = ?"))
                    .bind(v)
                    .bind(id)
                    .execute(&state.db.write)
                    .await?;
            }
        };
    }
    set!(p.name, "name = ?");
    set!(p.is_cooled.map(|v| v as i64), "is_cooled = ?");
    set!(p.has_amp_glow.map(|v| v as i64), "has_amp_glow = ?");
    set!(p.is_color.map(|v| v as i64), "is_color = ?");
    set!(p.bayer_pattern, "bayer_pattern = ?");
    set!(p.pixel_size_um_x, "pixel_size_um_x = ?");
    set!(p.full_well_adu, "full_well_adu = ?");
    set!(p.bit_depth, "bit_depth = ?");
    set!(p.dark_max_age_days, "dark_max_age_days = ?");
    set!(p.role, "role = ?");
    set!(p.is_confirmed.map(|v| v as i64), "is_confirmed = ?");
    set!(p.notes, "notes = ?");

    if let Some(now_cooled) = p.is_cooled {
        if (now_cooled as i64) != previously_cooled {
            regroup_darks(&state, id, now_cooled).await?;
            matcher::run(&state.db, None)
                .await
                .map_err(ApiError::Internal)?;
        }
    }

    let row = sqlx::query("SELECT * FROM cameras WHERE id = ?")
        .bind(id)
        .fetch_one(&state.db.read)
        .await?;
    Ok(Json(row_to_json(&row)))
}

/// Rebuild this camera's dark groups after its cooling status changed.
async fn regroup_darks(state: &AppState, camera_id: i64, is_cooled: bool) -> ApiResult<()> {
    let mut tx = state.db.write.begin().await?;

    // Drop the old groups; the frames survive and are re-grouped below.
    sqlx::query("DELETE FROM calibration_groups WHERE camera_id = ? AND group_type = 'dark'")
        .bind(camera_id)
        .execute(&mut *tx)
        .await?;

    let frames = sqlx::query(
        "SELECT id, calib_sig, session_id, exposure_s, set_temp_c, date_obs_utc
         FROM frames WHERE camera_id = ? AND frame_type = 'dark' AND deleted_at IS NULL
          ORDER BY date_obs_utc",
    )
    .bind(camera_id)
    .fetch_all(&mut *tx)
    .await?;

    for f in frames {
        let frame_id: i64 = f.get(0);
        let sig: String = f.get(1);
        // The whole point: uncooled darks carry a session id, cooled ones do not.
        let session_id: Option<i64> = if is_cooled { None } else { f.get(2) };
        let exposure: f64 = f.get(3);
        let set_temp: Option<f64> = f.get(4);
        let obs: String = f.get(5);

        let group = sqlx::query(
            "INSERT INTO calibration_groups
                (group_type, calib_sig, camera_id, session_id, exposure_s, set_temp_c,
                 frame_count, first_obs_utc, last_obs_utc)
             VALUES ('dark', ?, ?, ?, ?, ?, 1, ?, ?)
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
        .bind(&sig)
        .bind(camera_id)
        .bind(session_id)
        .bind(exposure)
        .bind(set_temp)
        .bind(&obs)
        .bind(&obs)
        .fetch_one(&mut *tx)
        .await?;

        sqlx::query("UPDATE frames SET calibration_group_id = ? WHERE id = ?")
            .bind(group.get::<i64, _>(0))
            .bind(frame_id)
            .execute(&mut *tx)
            .await?;
    }

    tx.commit().await?;
    Ok(())
}

async fn list_trains(State(state): State<AppState>) -> ApiResult<Json<Vec<Value>>> {
    let rows = sqlx::query(
        "SELECT ot.*, t.name AS telescope_name, c.name AS camera_name,
                (SELECT COUNT(*) FROM frames f
                   WHERE f.optical_train_id = ot.id AND f.deleted_at IS NULL) AS frame_count,
                (SELECT COUNT(*) FROM frames f
                   WHERE f.optical_train_id = ot.id AND f.frame_type = 'flat'
                     AND f.deleted_at IS NULL) AS flat_count
         FROM optical_trains ot
         JOIN telescopes t ON t.id = ot.telescope_id
         JOIN cameras    c ON c.id = ot.camera_id
         ORDER BY ot.name",
    )
    .fetch_all(&state.db.read)
    .await?;
    Ok(Json(rows_to_json(rows)))
}

#[derive(Debug, Deserialize)]
pub struct TrainPatch {
    pub name: Option<String>,
    pub effective_focal_length_mm: Option<f64>,
    pub mount_id: Option<i64>,
    pub corrector_id: Option<i64>,
    pub filter_wheel_id: Option<i64>,
    pub is_confirmed: Option<bool>,
}

async fn patch_train(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(p): Json<TrainPatch>,
) -> ApiResult<Json<Value>> {
    macro_rules! set {
        ($opt:expr, $sql:expr) => {
            if let Some(v) = $opt {
                sqlx::query(concat!("UPDATE optical_trains SET ", $sql, " WHERE id = ?"))
                    .bind(v)
                    .bind(id)
                    .execute(&state.db.write)
                    .await?;
            }
        };
    }
    set!(p.name, "name = ?");
    set!(p.effective_focal_length_mm, "effective_focal_length_mm = ?");
    set!(p.mount_id, "mount_id = ?");
    set!(p.corrector_id, "corrector_id = ?");
    set!(p.filter_wheel_id, "filter_wheel_id = ?");
    set!(p.is_confirmed.map(|v| v as i64), "is_confirmed = ?");

    let row = sqlx::query("SELECT * FROM optical_trains WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.db.read)
        .await?
        .ok_or_else(|| ApiError::not_found("optical train"))?;
    Ok(Json(row_to_json(&row)))
}

#[derive(Debug, Deserialize)]
pub struct MergeTrains {
    /// The train that will be absorbed into the one named in the path.
    pub source_id: i64,
}

/// Merge one optical train into another.
///
/// Auto-detection creates a train per distinct `(telescope, camera)` pair, and
/// a header typo or a renamed equipment profile produces a duplicate that
/// silently orphans every flat shot through the original. This is the repair.
async fn merge_trains(
    State(state): State<AppState>,
    Path(keep_id): Path<i64>,
    Json(m): Json<MergeTrains>,
) -> ApiResult<Json<Value>> {
    if m.source_id == keep_id {
        return Err(ApiError::bad_request("cannot merge a train into itself"));
    }

    let mut tx = state.db.write.begin().await?;
    for table in [
        "UPDATE frames SET optical_train_id = ? WHERE optical_train_id = ?",
        "UPDATE calibration_groups SET optical_train_id = ? WHERE optical_train_id = ?",
        "UPDATE calibration_masters SET optical_train_id = ? WHERE optical_train_id = ?",
        "UPDATE train_events SET optical_train_id = ? WHERE optical_train_id = ?",
    ] {
        sqlx::query(table)
            .bind(keep_id)
            .bind(m.source_id)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("DELETE FROM optical_trains WHERE id = ?")
        .bind(m.source_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    // Flats that were unreachable are now in scope, so re-match.
    let report = matcher::run(&state.db, None)
        .await
        .map_err(ApiError::Internal)?;
    Ok(Json(json!({ "merged_into": keep_id, "rematch": report })))
}

async fn list_train_events(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Vec<Value>>> {
    let rows = sqlx::query(
        "SELECT * FROM train_events WHERE optical_train_id = ? ORDER BY occurred_at DESC",
    )
    .bind(id)
    .fetch_all(&state.db.read)
    .await?;
    Ok(Json(rows_to_json(rows)))
}

#[derive(Debug, Deserialize)]
pub struct NewTrainEvent {
    pub occurred_at: String,
    pub kind: String,
    pub note: Option<String>,
}

/// Record that something in the optical train moved.
///
/// This is the strongest signal the flat matcher has: it hard-rejects any flat
/// on the other side of such an event, regardless of how recent the flat is.
async fn create_train_event(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(e): Json<NewTrainEvent>,
) -> ApiResult<Json<Value>> {
    const KINDS: [&str; 5] = [
        "disassembled",
        "cleaned",
        "rotated",
        "spacing_changed",
        "other",
    ];
    if !KINDS.contains(&e.kind.as_str()) {
        return Err(ApiError::bad_request(format!(
            "kind must be one of: {}",
            KINDS.join(", ")
        )));
    }

    let row = sqlx::query(
        "INSERT INTO train_events (optical_train_id, occurred_at, kind, note)
         VALUES (?, ?, ?, ?) RETURNING *",
    )
    .bind(id)
    .bind(&e.occurred_at)
    .bind(&e.kind)
    .bind(&e.note)
    .fetch_one(&state.db.write)
    .await?;

    // Flat validity just changed; recompute rather than leave stale matches.
    matcher::run(&state.db, None)
        .await
        .map_err(ApiError::Internal)?;
    Ok(Json(row_to_json(&row)))
}

async fn delete_train_event(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    sqlx::query("DELETE FROM train_events WHERE id = ?")
        .bind(id)
        .execute(&state.db.write)
        .await?;
    matcher::run(&state.db, None)
        .await
        .map_err(ApiError::Internal)?;
    Ok(StatusCode::NO_CONTENT)
}

// ── Calibration ──────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct GroupQuery {
    pub group_type: Option<String>,
    pub camera_id: Option<i64>,
}

async fn list_calibration_groups(
    State(state): State<AppState>,
    Query(q): Query<GroupQuery>,
) -> ApiResult<Json<Vec<Value>>> {
    let rows = sqlx::query(
        "SELECT g.*, c.name AS camera_name, c.is_cooled,
                fi.name AS filter_name, ot.name AS train_name,
                s.night_of, s.name AS session_name,
                (SELECT COUNT(*) FROM calibration_assignments a WHERE a.group_id = g.id) AS used_by
         FROM calibration_groups g
         JOIN cameras c ON c.id = g.camera_id
         LEFT JOIN filters fi ON fi.id = g.filter_id
         LEFT JOIN optical_trains ot ON ot.id = g.optical_train_id
         LEFT JOIN sessions s ON s.id = g.session_id
         WHERE (?1 IS NULL OR g.group_type = ?1)
           AND (?2 IS NULL OR g.camera_id = ?2)
         ORDER BY g.group_type, c.name, g.exposure_s, g.set_temp_c",
    )
    .bind(&q.group_type)
    .bind(q.camera_id)
    .fetch_all(&state.db.read)
    .await?;
    Ok(Json(rows_to_json(rows)))
}

#[derive(Debug, Deserialize)]
pub struct MatchRequest {
    pub target_id: Option<i64>,
}

async fn run_match(
    State(state): State<AppState>,
    Json(req): Json<MatchRequest>,
) -> ApiResult<Json<matcher::MatchReport>> {
    let report = matcher::run(&state.db, req.target_id)
        .await
        .map_err(ApiError::Internal)?;
    Ok(Json(report))
}

#[derive(Debug, Deserialize)]
pub struct CandidateQuery {
    /// Any light from the class you want candidates for.
    pub light_frame_id: i64,
    pub role: String,
}

/// Every calibration set that could serve a light, scored, rejections included.
async fn list_candidates(
    State(state): State<AppState>,
    Query(q): Query<CandidateQuery>,
) -> ApiResult<Json<Vec<matcher::CandidateView>>> {
    let role = parse_role(&q.role)?;
    let out = matcher::candidates_for_light(&state.db, q.light_frame_id, role)
        .await
        .map_err(ApiError::Internal)?;
    Ok(Json(out))
}

fn parse_role(raw: &str) -> ApiResult<astro_core::model::CalibRole> {
    raw.parse()
        .map_err(|_| ApiError::bad_request(format!("unknown calibration role {raw:?}")))
}

#[derive(Debug, Deserialize)]
pub struct AssignRequest {
    pub role: String,
    pub master_id: Option<i64>,
    pub group_id: Option<i64>,
    #[serde(flatten)]
    pub selector: matcher::LightSelector,
}

/// Pin a calibration set to a group of lights by hand.
///
/// The override for when the automatic answer is wrong or absent — a flat
/// rejected for being three weeks old when the optics genuinely have not moved,
/// say. The pin survives every later re-match.
async fn assign_calibration(
    State(state): State<AppState>,
    Json(req): Json<AssignRequest>,
) -> ApiResult<Json<Value>> {
    let role = parse_role(&req.role)?;
    let lights = req
        .selector
        .resolve(&state.db.read)
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    if lights.is_empty() {
        return Err(ApiError::bad_request("no lights matched that selection"));
    }

    let written = matcher::assign_manual(&state.db, role, req.master_id, req.group_id, &lights)
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;

    Ok(Json(json!({ "assigned": written, "lights": lights.len() })))
}

#[derive(Debug, Deserialize)]
pub struct UnpinRequest {
    pub role: String,
    #[serde(flatten)]
    pub selector: matcher::LightSelector,
}

/// Remove a manual pin and let automatic matching decide again.
async fn unpin_calibration(
    State(state): State<AppState>,
    Json(req): Json<UnpinRequest>,
) -> ApiResult<Json<Value>> {
    let role = parse_role(&req.role)?;
    let lights = req
        .selector
        .resolve(&state.db.read)
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;

    let cleared = matcher::unpin(&state.db, role, &lights)
        .await
        .map_err(ApiError::Internal)?;
    // Fill the gap straight away rather than leaving those lights uncalibrated.
    let report = matcher::run(&state.db, None)
        .await
        .map_err(ApiError::Internal)?;
    Ok(Json(json!({ "unpinned": cleared, "rematch": report })))
}

/// Which lights have which calibration, and which do not.
async fn coverage(State(state): State<AppState>) -> ApiResult<Json<Vec<Value>>> {
    let rows = sqlx::query(
        "SELECT COALESCE(t.name, 'unsorted') AS target_name,
                COALESCE(fi.name, '-')       AS filter_name,
                COALESCE(ot.name, '-')       AS train_name,
                f.target_id, f.filter_id, f.optical_train_id, f.panel_id,
                p.panel_index,
                f.exposure_s,
                -- Any frame from the class; the UI uses it to ask for candidates
                -- and to scope a manual assignment back to the whole class.
                MIN(f.id) AS sample_frame_id,
                COUNT(*) AS light_count,
                SUM(CASE WHEN EXISTS (SELECT 1 FROM calibration_assignments a
                        WHERE a.light_frame_id = f.id AND a.is_pinned = 1) THEN 1 ELSE 0 END) AS pinned,
                SUM(CASE WHEN EXISTS (SELECT 1 FROM calibration_assignments a
                        WHERE a.light_frame_id = f.id AND a.role='bias') THEN 1 ELSE 0 END) AS with_bias,
                SUM(CASE WHEN EXISTS (SELECT 1 FROM calibration_assignments a
                        WHERE a.light_frame_id = f.id AND a.role='dark') THEN 1 ELSE 0 END) AS with_dark,
                SUM(CASE WHEN EXISTS (SELECT 1 FROM calibration_assignments a
                        WHERE a.light_frame_id = f.id AND a.role='flat') THEN 1 ELSE 0 END) AS with_flat
         FROM frames f
         LEFT JOIN targets t  ON t.id  = f.target_id
         LEFT JOIN filters fi ON fi.id = f.filter_id
         LEFT JOIN optical_trains ot ON ot.id = f.optical_train_id
         LEFT JOIN mosaic_panels  p  ON p.id  = f.panel_id
         WHERE f.frame_type = 'light' AND f.is_rejected = 0 AND f.deleted_at IS NULL
         GROUP BY f.target_id, f.filter_id, f.optical_train_id, f.panel_id, f.exposure_s
         ORDER BY target_name, p.panel_index, filter_name",
    )
    .fetch_all(&state.db.read)
    .await?;
    Ok(Json(rows_to_json(rows)))
}

// ── Ingest ───────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct ScanRequest {
    pub path: String,
    /// Opt-in. The default is a copy that leaves the user's originals untouched.
    #[serde(default)]
    pub delete_source: bool,
    /// Optional user-asserted facts that take precedence over the headers.
    #[serde(flatten)]
    pub overrides: ingest::ImportOverrides,
}

async fn start_scan(
    State(state): State<AppState>,
    Json(req): Json<ScanRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let root = PathBuf::from(&req.path);
    if !root.is_dir() {
        return Err(ApiError::bad_request(format!(
            "{} is not a directory the server can read",
            req.path
        )));
    }
    // Validate here as well as in the pipeline so a bad date is a 400 rather
    // than a job that starts and then fails on every file.
    req.overrides
        .validate()
        .map_err(|e| ApiError::bad_request(e.to_string()))?;

    let job_id = ingest::start_scan(state, root, req.delete_source, req.overrides)
        .await
        .map_err(ApiError::Internal)?;
    // 202: the work continues after the response; follow it over SSE.
    Ok((StatusCode::ACCEPTED, Json(json!({ "job_id": job_id }))))
}

/// Accept uploaded FITS files.
///
/// Each field is streamed to a staging file rather than buffered: a 26 MP 16-bit
/// frame is 50 MB, and ten concurrent uploads must not become half a gigabyte of
/// resident memory.
async fn upload(
    State(state): State<AppState>,
    // Overrides ride on the query string rather than as multipart fields: a
    // browser sends parts in DOM order, so a field placed after the files would
    // only arrive after they had already been ingested.
    Query(overrides): Query<ingest::ImportOverrides>,
    mut multipart: Multipart,
) -> ApiResult<(StatusCode, Json<Value>)> {
    overrides
        .validate()
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let job_id = ingest::start_upload_job(&state, overrides)
        .await
        .map_err(ApiError::Internal)?;
    let staging = state.config.staging_dir();
    tokio::fs::create_dir_all(&staging)
        .await
        .map_err(|e| ApiError::Internal(e.into()))?;

    let mut results = Vec::new();
    let mut total = 0i64;

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::bad_request(format!("malformed upload: {e}")))?
    {
        let filename = field
            .file_name()
            .map(|s| s.to_string())
            .unwrap_or_else(|| "upload.fits".to_string());

        let staged = staging.join(format!("{}.upload", uuid::Uuid::new_v4()));
        let mut file = tokio::fs::File::create(&staged)
            .await
            .map_err(|e| ApiError::Internal(e.into()))?;

        let mut written = 0usize;
        let limit = state.config.max_upload_bytes();
        let mut too_big = false;
        while let Some(chunk) = field
            .chunk()
            .await
            .map_err(|e| ApiError::bad_request(format!("upload interrupted: {e}")))?
        {
            written += chunk.len();
            if written > limit {
                too_big = true;
                break;
            }
            file.write_all(&chunk)
                .await
                .map_err(|e| ApiError::Internal(e.into()))?;
        }
        file.flush().await.ok();
        drop(file);

        if too_big {
            tokio::fs::remove_file(&staged).await.ok();
            results.push(json!({
                "file": filename,
                "outcome": "failed",
                "detail": format!("exceeds the {} MiB upload limit", state.config.max_upload_mib),
            }));
            total += 1;
            continue;
        }

        total += 1;
        let outcome = ingest::ingest_uploaded_file(&state, job_id, &staged, &filename).await;
        // The staged copy is ours, so it is always cleaned up — unless the file
        // was held, in which case the ingest has already moved it somewhere it
        // can be confirmed from, and this is a no-op.
        tokio::fs::remove_file(&staged).await.ok();

        results.push(match outcome {
            Ok(ingest::ItemOutcome::Held { reason }) => {
                json!({ "file": filename, "outcome": "held", "detail": reason })
            }
            // A warning rides along with the import rather than replacing it:
            // the file is in, and the note says what was odd about it.
            Ok(ingest::ItemOutcome::Imported { frame_id, warning }) => json!({
                "file": filename,
                "outcome": "imported",
                "frame_id": frame_id,
                "warning": warning,
            }),
            Ok(ingest::ItemOutcome::Duplicate { frame_id }) => {
                json!({ "file": filename, "outcome": "duplicate", "frame_id": frame_id })
            }
            Ok(ingest::ItemOutcome::Skipped { reason }) => {
                json!({ "file": filename, "outcome": "skipped", "detail": reason })
            }
            Ok(ingest::ItemOutcome::Failed { stage, error }) => {
                json!({ "file": filename, "outcome": "failed", "stage": stage, "detail": error })
            }
            Err(e) => json!({ "file": filename, "outcome": "failed", "detail": e.to_string() }),
        });
    }

    sqlx::query("UPDATE ingest_jobs SET total = ? WHERE id = ?")
        .bind(total)
        .bind(job_id)
        .execute(&state.db.write)
        .await?;
    ingest::finish_upload_job(&state, job_id)
        .await
        .map_err(ApiError::Internal)?;

    Ok((
        StatusCode::OK,
        Json(json!({ "job_id": job_id, "results": results })),
    ))
}

/// Accept the frames a job held back, mismatch and all.
async fn confirm_held(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let imported = ingest::confirm_held(&state, id)
        .await
        .map_err(ApiError::Internal)?;
    Ok(Json(json!({ "job_id": id, "imported": imported })))
}

/// Drop the frames a job held back, and the copies staged behind them.
async fn discard_held(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let discarded = ingest::discard_held(&state, id)
        .await
        .map_err(ApiError::Internal)?;
    Ok(Json(json!({ "job_id": id, "discarded": discarded })))
}

async fn list_jobs(State(state): State<AppState>) -> ApiResult<Json<Vec<Value>>> {
    let rows = sqlx::query("SELECT * FROM ingest_jobs ORDER BY created_at DESC LIMIT 50")
        .fetch_all(&state.db.read)
        .await?;
    Ok(Json(rows_to_json(rows)))
}

async fn get_job(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<ingest::JobProgress>> {
    let p = ingest::job_progress(&state, id)
        .await
        .map_err(|_| ApiError::not_found("job"))?;
    Ok(Json(p))
}

async fn cancel_job(State(state): State<AppState>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let cancelled = state.ingest.cancel(id);
    Ok(Json(json!({ "cancelled": cancelled })))
}

async fn job_items(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Vec<Value>>> {
    // Failures first: on a large import that is the only part worth reading.
    let rows = sqlx::query(
        "SELECT * FROM ingest_items WHERE job_id = ?
         ORDER BY CASE state WHEN 'failed' THEN 0 WHEN 'skipped' THEN 1 ELSE 2 END, id
         LIMIT 2000",
    )
    .bind(id)
    .fetch_all(&state.db.read)
    .await?;
    Ok(Json(rows_to_json(rows)))
}

/// Live progress for a job of any kind — scan, upload, stack or calibrate.
///
/// Server-to-client only, and an `EventSource` reconnects by itself, which is
/// why this is SSE rather than a WebSocket. Nothing here is import-specific:
/// `state.ingest` owns one process-wide bus and `JobProgress.job_id` is the
/// filter, so a new kind of job becomes visible here by publishing to it. The
/// snapshot carries `kind` so the client can label the counters correctly.
async fn job_events(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let mut rx = state.ingest.subscribe();
    let initial = ingest::job_progress(&state, id).await.ok();

    let stream = async_stream::stream! {
        if let Some(p) = initial {
            if let Ok(e) = Event::default().json_data(&p) {
                yield Ok(e);
            }
        }
        loop {
            match rx.recv().await {
                Ok(p) if p.job_id == id => {
                    let terminal = matches!(p.state.as_str(), "done" | "failed" | "cancelled");
                    if let Ok(e) = Event::default().json_data(&p) {
                        yield Ok(e);
                    }
                    if terminal {
                        break;
                    }
                }
                Ok(_) => continue,
                // Lagged means this client fell behind; the next event resyncs
                // it, since every event carries the full snapshot.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    };

    Sse::new(stream).keep_alive(KeepAlive::default())
}

// ── Stacking and calibration ─────────────────────────────────────────────────

/// Start a stack job. 202 + `{job_id}`, exactly like `/api/ingest/scan`;
/// progress is followed on the existing `/api/ingest/:id/events` stream, which
/// carries stack snapshots because they publish to the same bus.
async fn start_stack(
    State(state): State<AppState>,
    Json(req): Json<stackjob::StackRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let plans = stackjob::preview(&state.db, &req).await?;
    if plans.is_empty() {
        return Err(ApiError::bad_request(
            "nothing to stack: no calibration group matched that scope",
        ));
    }
    if !plans.iter().any(|p| p.eligible) {
        // Every group was excluded, and the preview already knows why. Saying so
        // beats a job that finishes instantly having done nothing.
        let reasons: Vec<String> = plans
            .iter()
            .flat_map(|p| p.warnings.iter().cloned())
            .collect();
        return Err(ApiError::bad_request(format!(
            "nothing to stack: {}",
            reasons.join("; ")
        )));
    }

    let job_id = stackjob::start(state, req).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "job_id": job_id }))))
}

/// What a stack request would do, without doing it. Drives the form's live
/// summary, so it must stay cheap: queries only, no file IO.
async fn preview_stack(
    State(state): State<AppState>,
    Json(req): Json<stackjob::StackRequest>,
) -> ApiResult<Json<Value>> {
    let plans = stackjob::preview(&state.db, &req).await?;
    let eligible: Vec<_> = plans.iter().filter(|p| p.eligible).collect();
    Ok(Json(json!({
        "groups": plans,
        "eligible_groups": eligible.len(),
        "eligible_frames": eligible.iter().map(|p| p.frame_ids.len()).sum::<usize>(),
        "read_bytes": eligible.iter().map(|p| p.read_bytes).sum::<i64>(),
    })))
}

async fn list_masters(State(state): State<AppState>) -> ApiResult<Json<Vec<Value>>> {
    let rows = sqlx::query(
        "SELECT m.*, c.name AS camera_name, f.name AS filter_name, t.name AS train_name,
                -- Who owns it, in words. Masters are session-owned since `0011`, so
                -- this is the first thing a list of them has to say: the same
                -- master dark is useful to another night only as a copy.
                se.name AS session_name, se.night_of AS session_night,
                (SELECT COUNT(*) FROM master_source_frames s WHERE s.master_id = m.id)
                  AS live_source_frames,
                (SELECT COUNT(*) FROM calibrated_frame_masters cm
                  WHERE cm.master_id = m.id) AS used_by_count
         FROM calibration_masters m
         JOIN      cameras        c ON c.id = m.camera_id
         LEFT JOIN filters        f ON f.id = m.filter_id
         LEFT JOIN optical_trains t ON t.id = m.optical_train_id
         LEFT JOIN sessions       se ON se.id = m.session_id
         ORDER BY m.is_retired, m.master_type, m.created_at DESC",
    )
    .fetch_all(&state.db.read)
    .await?;
    Ok(Json(rows_to_json(rows)))
}

#[derive(Deserialize)]
struct MasterPatch {
    name: Option<String>,
    notes: Option<String>,
    is_retired: Option<bool>,
    /// Kept only to answer it properly. Calibration is session-owned since
    /// `0011`: a master's session decides which lights it may serve *and* where
    /// its file lives, so moving one is neither a metadata edit nor something
    /// this endpoint should do quietly. `POST :id/copy` is the operation that
    /// exists instead, and detaching — the old negative-id sentinel — would
    /// produce a master the matcher refuses for every light.
    session_id: Option<i64>,
}

async fn patch_master(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(patch): Json<MasterPatch>,
) -> ApiResult<Json<Value>> {
    if patch.session_id.is_some() {
        return Err(ApiError::Conflict(
            "a master cannot be moved between sessions: its session decides which lights it \
             may calibrate and which directory its file lives in. Copy it into the session \
             that needs it instead — POST /api/calibration/masters/:id/copy — which leaves \
             this one where it is and gives the other session its own file."
                .into(),
        ));
    }

    let row = sqlx::query(
        "UPDATE calibration_masters
            SET name       = COALESCE(?1, name),
                notes      = COALESCE(?2, notes),
                is_retired = COALESCE(?3, is_retired)
          WHERE id = ?4 RETURNING *",
    )
    .bind(patch.name)
    .bind(patch.notes)
    .bind(patch.is_retired.map(|v| v as i64))
    .bind(id)
    .fetch_optional(&state.db.write)
    .await?
    .ok_or_else(|| ApiError::not_found("master"))?;
    Ok(Json(row_to_json(&row)))
}

/// Delete a master and its file.
///
/// Refused while a calibrated frame depends on it. The foreign key would refuse
/// it too, but a raw constraint violation is not a sentence anyone can act on,
/// so the dependency is checked first and the answer names the alternative.
async fn delete_master(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let used: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM calibrated_frame_masters WHERE master_id = ?")
            .bind(id)
            .fetch_one(&state.db.read)
            .await?;
    if used > 0 {
        return Err(ApiError::Conflict(format!(
            "this master was used to calibrate {used} frame{}; retire it instead, so \
             their provenance stays answerable",
            if used == 1 { "" } else { "s" }
        )));
    }

    let path: Option<String> =
        sqlx::query_scalar("SELECT path FROM calibration_masters WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.db.read)
            .await?;
    let path = path.ok_or_else(|| ApiError::not_found("master"))?;

    sqlx::query("DELETE FROM calibration_masters WHERE id = ?")
        .bind(id)
        .execute(&state.db.write)
        .await?;
    // Row first: an orphaned file is recoverable, a row pointing at nothing is
    // a broken calibration.
    let _ = tokio::fs::remove_file(state.config.library_root.join(&path)).await;

    Ok(Json(json!({ "deleted": id })))
}

// ── Importing a master someone else built ────────────────────────────────────

/// Turn one file's outcome into the shape the frontend lists.
///
/// Deliberately the same envelope the uploader uses — `file` plus `outcome` plus
/// a human sentence — so the session view renders both with one component.
fn master_result(filename: &str, outcome: Result<masterimport::Outcome, anyhow::Error>) -> Value {
    match outcome {
        Ok(masterimport::Outcome::Imported {
            master_id,
            master_type,
            warnings,
        }) => json!({
            "file": filename,
            "outcome": "imported",
            "master_id": master_id,
            "master_type": master_type,
            "warnings": warnings,
        }),
        Ok(masterimport::Outcome::Duplicate {
            master_id,
            master_type,
            attached_to_session,
        }) => json!({
            "file": filename,
            "outcome": "duplicate",
            "master_id": master_id,
            "master_type": master_type,
            "detail": if attached_to_session {
                "already in the library; attached to this session"
            } else {
                "already in the library"
            },
        }),
        // The refusals this path makes are all things the user can act on — the
        // wrong kind of file, a missing camera, an impossible combination — so
        // the sentence goes through verbatim rather than becoming a 500.
        Err(e) => json!({
            "file": filename,
            "outcome": "failed",
            "detail": format!("{e:#}"),
        }),
    }
}

/// Upload one or more already-built masters.
///
/// Assertions ride on the query string for the same reason the frame uploader's
/// do: a browser sends multipart parts in DOM order, so a field placed after the
/// files would arrive after they had already been imported.
async fn import_master(
    State(state): State<AppState>,
    Query(req): Query<masterimport::MasterImport>,
    mut multipart: Multipart,
) -> ApiResult<Json<Value>> {
    req.validate()
        .map_err(|e| ApiError::bad_request(e.to_string()))?;

    let staging = state.config.staging_dir();
    tokio::fs::create_dir_all(&staging)
        .await
        .map_err(|e| ApiError::Internal(e.into()))?;

    let mut results = Vec::new();

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::bad_request(format!("malformed upload: {e}")))?
    {
        let filename = field
            .file_name()
            .map(|s| s.to_string())
            .unwrap_or_else(|| "master.fits".to_string());

        let staged = staging.join(format!("{}.master", uuid::Uuid::new_v4()));
        let mut file = tokio::fs::File::create(&staged)
            .await
            .map_err(|e| ApiError::Internal(e.into()))?;

        let mut written = 0usize;
        let limit = state.config.max_upload_bytes();
        let mut too_big = false;
        while let Some(chunk) = field
            .chunk()
            .await
            .map_err(|e| ApiError::bad_request(format!("upload interrupted: {e}")))?
        {
            written += chunk.len();
            if written > limit {
                too_big = true;
                break;
            }
            file.write_all(&chunk)
                .await
                .map_err(|e| ApiError::Internal(e.into()))?;
        }
        file.flush().await.ok();
        drop(file);

        if too_big {
            tokio::fs::remove_file(&staged).await.ok();
            results.push(json!({
                "file": filename,
                "outcome": "failed",
                // Masters are the largest files in the library — a 32-bit 60 MP
                // master is a quarter of a gigabyte — so this limit is the one
                // most likely to be hit, and the message names the way round it.
                "detail": format!(
                    "exceeds the {} MiB upload limit; import it by server path instead",
                    state.config.max_upload_mib
                ),
            }));
            continue;
        }

        let outcome = masterimport::import(&state, &staged, &filename, &req).await;
        tokio::fs::remove_file(&staged).await.ok();
        results.push(master_result(&filename, outcome));
    }

    if results.is_empty() {
        return Err(ApiError::bad_request("no file was uploaded"));
    }
    Ok(Json(json!({ "results": results })))
}

#[derive(Deserialize)]
struct MasterImportPath {
    /// A single file on the server. Masters are big enough that a browser upload
    /// is the slow path, and the folder scan already established that pointing
    /// the server at its own filesystem is how bulk work gets done here.
    path: String,
    #[serde(flatten)]
    req: masterimport::MasterImport,
}

async fn import_master_path(
    State(state): State<AppState>,
    Json(body): Json<MasterImportPath>,
) -> ApiResult<Json<Value>> {
    body.req
        .validate()
        .map_err(|e| ApiError::bad_request(e.to_string()))?;

    let source = PathBuf::from(&body.path);
    let meta = tokio::fs::metadata(&source)
        .await
        .map_err(|_| ApiError::bad_request(format!("{} cannot be read", body.path)))?;
    if meta.is_dir() {
        return Err(ApiError::bad_request(format!(
            "{} is a folder. Import masters one file at a time — each one needs its own \
             answer about whether its bias has been subtracted.",
            body.path
        )));
    }

    let filename = source
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| body.path.clone());

    let outcome = masterimport::import(&state, &source, &filename, &body.req).await;
    Ok(Json(
        json!({ "results": [master_result(&filename, outcome)] }),
    ))
}

/// Copy a master into another session, which is how one night's calibration is
/// reused by another now that masters are session-owned.
///
/// Returns the new master, or the existing one when this copy had already been
/// made — copying is idempotent, because the copy's bytes are a pure function of
/// the source and the target session.
async fn copy_master(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<masterimport::MasterCopy>,
) -> ApiResult<Json<Value>> {
    match masterimport::copy_into_session(&state, id, &req).await {
        Ok(outcome) => Ok(Json(
            serde_json::to_value(outcome).map_err(anyhow::Error::from)?,
        )),
        // Everything this can refuse is a statement about the request — the
        // master is retired, it is already in that session, the session is gone —
        // so it belongs in front of the user rather than in a 500.
        Err(e) => Err(ApiError::Conflict(e.to_string())),
    }
}

async fn master_file(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<axum::response::Response, ApiError> {
    let row = sqlx::query("SELECT path FROM calibration_masters WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.db.read)
        .await?
        .ok_or_else(|| ApiError::not_found("master"))?;
    serve_library_file(&state, row.get(0)).await
}

/// Start a calibrate job.
async fn start_calibrate(
    State(state): State<AppState>,
    Json(req): Json<calibratejob::CalibrateRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let plan = calibratejob::preview(&state.db, &req).await?;
    if plan.total_lights == 0 {
        return Err(ApiError::bad_request(
            "nothing to calibrate: no light frame matched that scope",
        ));
    }
    if plan.ready == 0 {
        return Err(ApiError::bad_request(format!(
            "nothing to calibrate: {} light{} already calibrated, {} still waiting on a \
             master that has not been stacked",
            plan.already_calibrated,
            if plan.already_calibrated == 1 {
                " is"
            } else {
                "s are"
            },
            plan.missing_masters,
        )));
    }

    let job_id = calibratejob::start(state, req).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "job_id": job_id }))))
}

async fn preview_calibrate(
    State(state): State<AppState>,
    Json(req): Json<calibratejob::CalibrateRequest>,
) -> ApiResult<Json<calibratejob::CalibratePlan>> {
    Ok(Json(calibratejob::preview(&state.db, &req).await?))
}

#[derive(Deserialize)]
struct CalibratedQuery {
    frame_id: Option<i64>,
    session_id: Option<i64>,
    #[serde(default)]
    include_superseded: bool,
}

async fn list_calibrated(
    State(state): State<AppState>,
    Query(q): Query<CalibratedQuery>,
) -> ApiResult<Json<Vec<Value>>> {
    let rows = sqlx::query(
        "SELECT cf.*, f.path AS source_path, f.date_obs_utc, f.exposure_s,
                t.name AS target_name, fi.name AS filter_name
         FROM calibrated_frames cf
         JOIN      frames  f  ON f.id  = cf.source_frame_id
         LEFT JOIN targets t  ON t.id  = f.target_id
         LEFT JOIN filters fi ON fi.id = f.filter_id
         WHERE (? = 1 OR cf.is_superseded = 0)
           AND (?2 IS NULL OR cf.source_frame_id = ?2)
           AND (?3 IS NULL OR f.session_id = ?3)
         ORDER BY cf.created_at DESC, cf.id DESC",
    )
    .bind(q.include_superseded as i64)
    .bind(q.frame_id)
    .bind(q.session_id)
    .fetch_all(&state.db.read)
    .await?;
    Ok(Json(rows_to_json(rows)))
}

/// Delete a calibrated output and its file. Always allowed: it is derived, and
/// the light it came from is untouched.
async fn delete_calibrated(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let path: Option<String> =
        sqlx::query_scalar("SELECT path FROM calibrated_frames WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.db.read)
            .await?;
    let path = path.ok_or_else(|| ApiError::not_found("calibrated frame"))?;

    sqlx::query("DELETE FROM calibrated_frames WHERE id = ?")
        .bind(id)
        .execute(&state.db.write)
        .await?;
    let _ = tokio::fs::remove_file(state.config.library_root.join(&path)).await;
    Ok(Json(json!({ "deleted": id })))
}

async fn calibrated_file(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<axum::response::Response, ApiError> {
    let row = sqlx::query("SELECT path FROM calibrated_frames WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.db.read)
        .await?
        .ok_or_else(|| ApiError::not_found("calibrated frame"))?;
    serve_library_file(&state, row.get(0)).await
}

/// Stream a library file as a download.
///
/// The path comes from the database rather than the request, so traversal is not
/// reachable — but these are the first endpoints to serve an arbitrary stored
/// path, and a stored path is only as trustworthy as whatever wrote it, so the
/// shape is checked anyway.
async fn serve_library_file(
    state: &AppState,
    relative: String,
) -> Result<axum::response::Response, ApiError> {
    let path = std::path::Path::new(&relative);
    if path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(ApiError::bad_request("stored path is not library-relative"));
    }
    let absolute = state.config.library_root.join(path);
    let file = tokio::fs::File::open(&absolute)
        .await
        .map_err(|_| ApiError::not_found("file"))?;
    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "frame.fits".into());

    let body = axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(file));
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/fits".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
        ],
        body,
    )
        .into_response())
}

// ── Stats ────────────────────────────────────────────────────────────────────

async fn integration(State(state): State<AppState>) -> ApiResult<Json<Vec<Value>>> {
    let rows = sqlx::query(
        "SELECT * FROM v_integration_summary ORDER BY target_name, panel_index, filter_name",
    )
    .fetch_all(&state.db.read)
    .await?;
    Ok(Json(rows_to_json(rows)))
}

async fn overview(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let row = sqlx::query(
        "SELECT
            (SELECT COUNT(*) FROM frames WHERE deleted_at IS NULL AND frame_type='light')    AS lights,
            (SELECT COUNT(*) FROM frames WHERE deleted_at IS NULL AND frame_type='dark')     AS darks,
            (SELECT COUNT(*) FROM frames WHERE deleted_at IS NULL AND frame_type='flat')     AS flats,
            (SELECT COUNT(*) FROM frames WHERE deleted_at IS NULL AND frame_type='bias')     AS bias,
            (SELECT COUNT(*) FROM frames WHERE deleted_at IS NULL AND frame_type='darkflat') AS darkflats,
            (SELECT COUNT(*) FROM targets)  AS targets,
            (SELECT COUNT(*) FROM sessions) AS sessions,
            (SELECT COUNT(*) FROM frames WHERE deleted_at IS NULL AND needs_review = 1) AS needs_review,
            (SELECT COUNT(*) FROM frames WHERE deleted_at IS NULL AND thumb_state = 'pending') AS thumbs_pending,
            (SELECT COUNT(*) FROM frames WHERE deleted_at IS NULL AND stats_state = 'pending') AS stats_pending,
            (SELECT COUNT(*) FROM frames WHERE deleted_at IS NULL AND solve_state = 'pending') AS solves_pending,
            (SELECT COUNT(*) FROM frame_target_suggestions s JOIN frames f ON f.id = s.frame_id
               WHERE s.state = 'open' AND f.deleted_at IS NULL AND f.target_id IS NULL)
              AS suggestions_open,
            (SELECT COALESCE(SUM(exposure_s),0) FROM frames
               WHERE deleted_at IS NULL AND frame_type='light' AND is_rejected = 0) AS total_integration_s,
            (SELECT COALESCE(SUM(file_size),0) FROM frames WHERE deleted_at IS NULL) AS total_bytes",
    )
    .fetch_one(&state.db.read)
    .await?;
    Ok(Json(row_to_json(&row)))
}

/// Frames the importer was not confident about.
async fn review_queue(State(state): State<AppState>) -> ApiResult<Json<Vec<Value>>> {
    let rows = sqlx::query(
        "SELECT * FROM v_frames_full WHERE needs_review = 1
         ORDER BY auto_confidence ASC, date_obs_utc DESC LIMIT 500",
    )
    .fetch_all(&state.db.read)
    .await?;
    Ok(Json(rows_to_json(rows)))
}

// ── Field identification ─────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct SuggestionQuery {
    /// Restrict to one session. Absent reports across the whole library.
    pub session_id: Option<i64>,
}

/// The unidentified frames of a session, gathered into one entry per object.
///
/// Grouped rather than listed per frame because a session holds several objects
/// and the decision the user is making is per object: "these forty-two frames
/// are M 31" is one click, forty-two times is not a feature.
async fn list_suggestions(
    State(state): State<AppState>,
    Query(q): Query<SuggestionQuery>,
) -> ApiResult<Json<Vec<identify::FieldGroup>>> {
    let groups = identify::groups(&state, q.session_id)
        .await
        .map_err(ApiError::Internal)?;
    Ok(Json(groups))
}

/// Accept a suggestion for one field's worth of frames.
async fn accept_suggestion(
    State(state): State<AppState>,
    Json(req): Json<identify::AcceptRequest>,
) -> ApiResult<Json<identify::AcceptOutcome>> {
    if req.frame_ids.is_empty() {
        return Err(ApiError::bad_request("no frames were given to accept"));
    }
    let outcome = identify::accept(&state, &req)
        .await
        .map_err(ApiError::Internal)?;
    Ok(Json(outcome))
}

async fn reject_suggestion(
    State(state): State<AppState>,
    Json(body): Json<FrameIds>,
) -> ApiResult<Json<Value>> {
    let rejected = identify::reject(&state, &body.ids)
        .await
        .map_err(ApiError::Internal)?;
    Ok(Json(json!({ "rejected": rejected })))
}

#[derive(Debug, Deserialize)]
pub struct RescanRequest {
    pub session_id: Option<i64>,
    #[serde(default)]
    pub frame_ids: Vec<i64>,
}

impl RescanRequest {
    fn scope(&self) -> identify::Scope {
        match (self.frame_ids.is_empty(), self.session_id) {
            (false, _) => identify::Scope::Frames,
            (true, Some(id)) => identify::Scope::Session(id),
            (true, None) => identify::Scope::All,
        }
    }
}

/// Recompute suggestions from coordinates already in the database.
///
/// Deliberately separate from re-solving: this is pure database work and returns
/// immediately, where a re-solve is minutes to hours of subprocesses.
async fn rescan_suggestions(
    State(state): State<AppState>,
    Json(req): Json<RescanRequest>,
) -> ApiResult<Json<identify::BackfillReport>> {
    let report = identify::backfill(&state, req.scope(), &req.frame_ids)
        .await
        .map_err(ApiError::Internal)?;
    Ok(Json(report))
}

#[derive(Debug, Deserialize)]
pub struct SolveRequest {
    pub session_id: Option<i64>,
    #[serde(default)]
    pub frame_ids: Vec<i64>,
    /// Re-solve frames that already carry a WCS. Off by default: a header solve
    /// is authoritative, and replacing it is something to ask for explicitly.
    #[serde(default)]
    pub force: bool,
}

/// Queue frames for plate solving.
///
/// Rides the existing deferred queue rather than introducing a second worker, so
/// solving inherits its CPU limit and its restart recovery for free.
async fn solve_frames(
    State(state): State<AppState>,
    Json(req): Json<SolveRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let mut sql = String::from(
        "SELECT id FROM frames
         WHERE frame_type = 'light' AND deleted_at IS NULL AND materialized = 1",
    );
    if !req.force {
        sql.push_str(" AND coord_source <> 'wcs'");
    }
    if !req.frame_ids.is_empty() {
        let list: Vec<String> = req.frame_ids.iter().map(i64::to_string).collect();
        // Bound the list rather than binding N parameters: the ids come from a
        // group the server itself produced, and they are integers by the time
        // serde is done with them.
        sql.push_str(&format!(" AND id IN ({})", list.join(",")));
    } else if let Some(session_id) = req.session_id {
        sql.push_str(&format!(" AND session_id = {session_id}"));
    }

    let rows = sqlx::query(&sql).fetch_all(&state.db.read).await?;
    let ids: Vec<i64> = rows.iter().map(|r| r.get(0)).collect();
    if ids.is_empty() {
        return Ok((StatusCode::ACCEPTED, Json(json!({ "queued": 0 }))));
    }

    let list: Vec<String> = ids.iter().map(i64::to_string).collect();
    sqlx::query(&format!(
        "UPDATE frames SET solve_state = 'pending' WHERE id IN ({})",
        list.join(",")
    ))
    .execute(&state.db.write)
    .await?;

    for id in &ids {
        state.ingest.defer(*id);
    }
    Ok((StatusCode::ACCEPTED, Json(json!({ "queued": ids.len() }))))
}

#[derive(Debug, Deserialize)]
pub struct CatalogQuery {
    pub q: String,
    pub limit: Option<i64>,
}

/// Look up catalogue objects by designation, alias or common name — what the
/// rename box needs when the suggested answer is not the right one.
async fn search_catalog(
    State(state): State<AppState>,
    Query(q): Query<CatalogQuery>,
) -> ApiResult<Json<Vec<crate::catalog::CatalogEntry>>> {
    let hits = crate::catalog::search(&state.db.read, &q.q, q.limit.unwrap_or(20))
        .await
        .map_err(ApiError::Internal)?;
    Ok(Json(hits))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Axum builds its route table eagerly and panics on an overlap, so simply
    /// constructing the router is the test. Worth having: the master routes put
    /// two static segments — `import`, `import-path` — where `:id` also matches,
    /// and that resolves in matchit rather than anywhere visible in this file.
    #[test]
    fn every_route_can_coexist() {
        let _: Router<AppState> = router();
    }

    /// The session edit form posts every field it holds, so a date box the user
    /// cleared arrives as `""`. Stored verbatim it became a night no frame could
    /// match, and the next import held every file it was given.
    #[tokio::test]
    async fn clearing_a_session_date_stores_no_date_rather_than_an_empty_one() {
        let h = crate::ingest::tests::Harness::new().await;
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO sessions (night_of, name) VALUES ('2026-07-18', 'Nuit') RETURNING id",
        )
        .fetch_one(&h.state.db.write)
        .await
        .unwrap();

        let _ = patch_session(
            State(h.state.clone()),
            Path(id),
            Json(SessionPatch {
                night_of: Some(String::new()),
                ..SessionPatch::default()
            }),
        )
        .await
        .unwrap();

        let night: Option<String> =
            sqlx::query_scalar("SELECT night_of FROM sessions WHERE id = ?")
                .bind(id)
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        assert_eq!(night, None, "a cleared date must be NULL, never \"\"");

        // A field the form did not send is still left alone.
        let name: Option<String> = sqlx::query_scalar("SELECT name FROM sessions WHERE id = ?")
            .bind(id)
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(name.as_deref(), Some("Nuit"));
    }

    /// Correcting a session's night is metadata, not a move: the directory is
    /// the session id, so a date typed a day off is an `UPDATE` and nothing on
    /// disk changes. The frames still have to be found where the database says
    /// they are afterwards, which is what this checks.
    #[tokio::test]
    async fn renaming_a_session_leaves_its_files_alone() {
        let h = crate::ingest::tests::Harness::new().await;
        h.write_frame(
            "Light/M31/frame_001.fits",
            &[
                ("IMAGETYP", "'LIGHT'"),
                ("DATE-OBS", "'2026-07-25T22:14:03.250'"),
                ("EXPTIME", "300.0"),
                ("OBJECT", "'M 31'"),
                ("INSTRUME", "'ZWO ASI2600MM Pro'"),
                ("GAIN", "100"),
            ],
        );
        h.scan().await.unwrap();

        let (frame_id, before): (i64, String) =
            sqlx::query_as("SELECT id, path FROM frames LIMIT 1")
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        let session_id: i64 = sqlx::query_scalar("SELECT session_id FROM frames WHERE id = ?")
            .bind(frame_id)
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert!(
            before.starts_with(&format!("data/sessions/{session_id}/lights/m-31/p00/")),
            "{before}"
        );

        sqlx::query(
            "UPDATE sessions SET night_of = '2026-07-26', name = 'Autre nuit' WHERE id = ?",
        )
        .bind(session_id)
        .execute(&h.state.db.write)
        .await
        .unwrap();
        // The same call a session edit makes for every frame it touches.
        relocate_frame(&h.state, frame_id).await.unwrap();

        let after: String = sqlx::query_scalar("SELECT path FROM frames WHERE id = ?")
            .bind(frame_id)
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(after, before, "a night correction must not move anything");
        assert!(h.state.config.library_root.join(&after).exists());
    }
}
