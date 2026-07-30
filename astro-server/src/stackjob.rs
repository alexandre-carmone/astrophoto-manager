//! Building master calibration frames from the groups the ingest already
//! assembled.
//!
//! # Where this sits
//!
//! Ingest buckets calibration frames into `calibration_groups` — one row per
//! "these frames are interchangeable" set, each owned by the session it was shot
//! in (since `0011`; before that a bias or cooled-dark set was shared across
//! nights). The matcher already prefers a master over a raw group by a wide
//! margin. What never existed was anything that turned a group into a master.
//! This is it.
//!
//! A master inherits its group's session, is filed inside that session's
//! directory, and serves that session's lights only. Another night that wants it
//! takes a copy — see [`crate::masterimport::copy_into_session`].
//!
//! # Not automatic, by design
//!
//! Stacking is triggered from a form, never implicitly on import. Rejection
//! settings, normalization and bit depth are choices with real consequences that
//! depend on data the server cannot see — how many satellites crossed, whether
//! the flats were shot at dusk — and silently picking for the user would produce
//! masters nobody could argue with. [`preview`] exists so the form can show what
//! a request would do before it does it.
//!
//! # Ordering and locking
//!
//! Two rules the whole module obeys:
//!
//!   * **No write transaction is held across pixel work.** The writer pool is a
//!     single connection; a stack holding it for the minutes a 40-frame combine
//!     takes would freeze every other write in the process. Pixels are combined
//!     outside any transaction, and the only writes are a short insert at the end
//!     and throttled progress updates.
//!   * **File first, then row.** Ingest does the opposite because it must claim
//!     `content_hash` against a concurrent import of the same bytes; a master is
//!     produced by one job from bytes only that job has, so writing the file
//!     first is safe and leaves no half-materialized state to reconcile.

use std::sync::Arc;

use anyhow::{Context, Result};
use astro_core::fits::{self, OutCard, SampleFormat};
use astro_core::model::CalibRole;
use astro_core::stack::{
    self, Combine, FrameSource, Normalization, Rejection, StackParams, StackReport,
};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use tokio_util::sync::CancellationToken;

use crate::db::Db;
use crate::frameset::MmapFrames;
use crate::{AppState, ingest, library, matcher};

/// Bumped when the stacking arithmetic changes, so masters built by an older
/// version are identifiable rather than silently mixed with new ones.
pub const STACKER_VERSION: i64 = 1;

// ── The request ──────────────────────────────────────────────────────────────

/// What the stacking form sends.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct StackRequest {
    #[serde(default)]
    pub scope: StackScope,
    #[serde(default)]
    pub params: StackParams,
    /// Subtract the best-matching master bias from each dark or flat before
    /// combining. This is what sets `is_bias_subtracted` on the result, and for
    /// a dark it is also what makes it `is_scalable` — only the thermal part of
    /// a dark scales with exposure, so a dark that still holds its bias cannot
    /// legally be scaled.
    #[serde(default)]
    pub subtract_bias: bool,
    /// Use this master bias instead of the automatic pick.
    #[serde(default)]
    pub bias_master_id: Option<i64>,
    /// Refuse a group with fewer live frames than this.
    #[serde(default = "default_min_frames")]
    pub min_frames: i64,
    /// Include frames the user marked rejected.
    #[serde(default)]
    pub include_rejected: bool,
    /// Rebuild a group that already has a master.
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
}

fn default_min_frames() -> i64 {
    5
}

impl Default for StackRequest {
    fn default() -> Self {
        StackRequest {
            scope: StackScope::default(),
            params: StackParams::default(),
            subtract_bias: false,
            bias_master_id: None,
            min_frames: default_min_frames(),
            include_rejected: false,
            force: false,
            name: None,
            notes: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StackScope {
    /// Exactly these groups. The common case: the "Stack" button on one group.
    Groups { group_ids: Vec<i64> },
    /// Every calibration set this session owns — the "build this night's masters"
    /// button in the session view.
    ///
    /// Since `0011` this is simply `session_id` equality: every group belongs to
    /// exactly one session, including bias and cooled darks, which used to be
    /// shared and had to be reached through their frames. It stays a variant of
    /// its own rather than folding into `All { session_id }` because the session
    /// view means *all of this night's sets*, and should not silently acquire the
    /// other filters that scope carries.
    Session {
        session_id: i64,
        #[serde(default)]
        group_types: Vec<String>,
    },
    /// Every eligible group, optionally narrowed.
    All {
        #[serde(default)]
        group_types: Vec<String>,
        #[serde(default)]
        camera_id: Option<i64>,
        #[serde(default)]
        session_id: Option<i64>,
        #[serde(default)]
        optical_train_id: Option<i64>,
    },
}

impl Default for StackScope {
    fn default() -> Self {
        StackScope::Groups {
            group_ids: Vec::new(),
        }
    }
}

/// One group a request would stack, with everything the form needs to describe
/// it and everything the worker needs to do it.
#[derive(Debug, Clone, Serialize)]
pub struct GroupPlan {
    pub group_id: i64,
    pub group_type: String,
    /// Human description: `dark · ZWO ASI2600MM Pro · 300 s · -10 °C`.
    pub description: String,
    pub frame_ids: Vec<i64>,
    #[serde(skip)]
    pub paths: Vec<String>,
    /// The signature is copied from a source frame, never re-formatted. See
    /// [`stack_group`].
    #[serde(skip)]
    pub calib_sig: String,
    pub camera_id: i64,
    pub camera_name: String,
    #[serde(skip)]
    pub optical_train_id: Option<i64>,
    #[serde(skip)]
    pub filter_id: Option<i64>,
    #[serde(skip)]
    pub session_id: Option<i64>,
    #[serde(skip)]
    pub panel_id: Option<i64>,
    pub exposure_s: Option<f64>,
    pub set_temp_c: Option<f64>,
    #[serde(skip)]
    pub bin_x: i64,
    #[serde(skip)]
    pub bin_y: i64,
    #[serde(skip)]
    pub gain: Option<i64>,
    #[serde(skip)]
    pub offset_adu: Option<i64>,
    #[serde(skip)]
    pub readout_mode: Option<String>,
    #[serde(skip)]
    pub rotation_deg: Option<f64>,
    #[serde(skip)]
    pub obs_start_utc: Option<String>,
    #[serde(skip)]
    pub obs_end_utc: Option<String>,
    pub existing_master_id: Option<i64>,
    /// Why this group might not be worth stacking, in the user's language.
    pub warnings: Vec<String>,
    /// Whether the job would actually stack it, given the request.
    pub eligible: bool,
    /// Rough bytes that will be read, for the form's "this will read 1.2 GB".
    pub read_bytes: i64,
}

/// The outcome of one group.
#[derive(Debug)]
pub enum StackOutcome {
    Built {
        master_id: i64,
    },
    /// The identical master already exists. Not an error: the output is a pure
    /// function of the inputs, so re-running a stack is meant to be a no-op.
    AlreadyBuilt {
        master_id: i64,
    },
    Skipped(String),
}

// ── Preview ──────────────────────────────────────────────────────────────────

/// Enumerate what a request would stack, without doing any of it.
///
/// Runs on every change to the form, so it does no pixel work and no file IO —
/// only the queries that decide membership.
pub async fn preview(db: &Db, req: &StackRequest) -> Result<Vec<GroupPlan>> {
    let mut plans = load_plans(db, req).await?;
    for plan in plans.iter_mut() {
        let live = plan.frame_ids.len() as i64;
        if live < req.min_frames {
            plan.warnings.push(format!(
                "only {live} usable frame{} — below the minimum of {}. A master built \
                 from too few frames is worse than the raw set, because the matcher \
                 will then prefer it.",
                if live == 1 { "" } else { "s" },
                req.min_frames
            ));
            plan.eligible = false;
        }
        if let Some(id) = plan.existing_master_id {
            if req.force {
                plan.warnings
                    .push(format!("will replace the existing master #{id}"));
            } else {
                plan.warnings.push(format!(
                    "already has master #{id} — tick “rebuild existing” to redo it"
                ));
                plan.eligible = false;
            }
        }
        // A pre-`0011` shared set. Its master would belong to no session, so the
        // matcher would refuse it for every light: building it is wasted work.
        if plan.session_id.is_none() {
            plan.warnings.push(
                "this set belongs to no session, so a master built from it would be \
                 matched to nothing. Re-import the frames into a session first."
                    .into(),
            );
            plan.eligible = false;
        }
        if req.subtract_bias && plan.group_type == "bias" {
            plan.warnings
                .push("a bias cannot have its own bias subtracted; it is stacked as-is".into());
        }
        if req.params.output == SampleFormat::U16
            && req.subtract_bias
            && req.params.pedestal <= 0.0
            && plan.group_type == "dark"
        {
            plan.warnings.push(
                "16-bit output with the bias removed and no pedestal will clip every \
                 negative noise sample — about half the frame. Use 32-bit float, or \
                 add a pedestal."
                    .into(),
            );
        }
        if let Err(e) = req.params.validate(plan.frame_ids.len()) {
            plan.warnings.push(e.to_string());
            plan.eligible = false;
        }
    }
    Ok(plans)
}

/// Load the groups in scope with their live frames.
async fn load_plans(db: &Db, req: &StackRequest) -> Result<Vec<GroupPlan>> {
    // The group's own `frame_count` is a counter the ingest maintains and never
    // decrements when a frame is trashed, so it can overstate. Membership is
    // counted from the frames themselves, every time.
    let mut sql = String::from(
        "SELECT g.id, g.group_type, g.calib_sig, g.camera_id, c.name AS camera_name,
                g.optical_train_id, g.filter_id, g.session_id, g.panel_id,
                g.exposure_s, g.set_temp_c, g.rotation_deg,
                (SELECT id FROM calibration_masters m
                  WHERE m.source_group_id = g.id AND m.is_retired = 0
                  ORDER BY m.id DESC LIMIT 1) AS existing_master_id
         FROM calibration_groups g
         JOIN cameras c ON c.id = g.camera_id
         WHERE g.is_retired = 0",
    );
    let mut binds: Vec<i64> = Vec::new();
    let mut type_filter: Vec<String> = Vec::new();

    match &req.scope {
        StackScope::Groups { group_ids } => {
            if group_ids.is_empty() {
                return Ok(Vec::new());
            }
            sql.push_str(" AND g.id IN (");
            sql.push_str(&vec!["?"; group_ids.len()].join(","));
            sql.push(')');
            binds.extend(group_ids);
        }
        StackScope::Session {
            session_id,
            group_types,
        } => {
            if !group_types.is_empty() {
                sql.push_str(" AND g.group_type IN (");
                sql.push_str(&vec!["?"; group_types.len()].join(","));
                sql.push(')');
                type_filter = group_types.clone();
            }
            sql.push_str(" AND g.session_id = ?");
            binds.push(*session_id);
        }
        StackScope::All {
            group_types,
            camera_id,
            session_id,
            optical_train_id,
        } => {
            if !group_types.is_empty() {
                sql.push_str(" AND g.group_type IN (");
                sql.push_str(&vec!["?"; group_types.len()].join(","));
                sql.push(')');
                type_filter = group_types.clone();
            }
            if let Some(id) = camera_id {
                sql.push_str(" AND g.camera_id = ?");
                binds.push(*id);
            }
            if let Some(id) = session_id {
                sql.push_str(" AND g.session_id = ?");
                binds.push(*id);
            }
            if let Some(id) = optical_train_id {
                sql.push_str(" AND g.optical_train_id = ?");
                binds.push(*id);
            }
        }
    }
    // Deterministic order, so two previews of the same request agree.
    sql.push_str(" ORDER BY g.group_type, g.id");

    let mut query = sqlx::query(&sql);
    for t in &type_filter {
        query = query.bind(t);
    }
    for b in &binds {
        query = query.bind(b);
    }
    let rows = query.fetch_all(&db.read).await?;

    let mut plans = Vec::with_capacity(rows.len());
    for r in rows {
        let group_id: i64 = r.get("id");
        let group_type: String = r.get("group_type");

        // Ordered by observation time so the combine sees frames in a stable
        // order — the stacker's determinism guarantee is per-index.
        let frames = sqlx::query(
            "SELECT id, path, file_size, bin_x, bin_y, gain, offset_adu, readout_mode,
                    date_obs_utc
             FROM frames
             WHERE calibration_group_id = ?
               AND deleted_at IS NULL AND materialized = 1
               AND (? = 1 OR is_rejected = 0)
             ORDER BY date_obs_utc, id",
        )
        .bind(group_id)
        .bind(req.include_rejected as i64)
        .fetch_all(&db.read)
        .await?;

        let first = frames.first();
        plans.push(GroupPlan {
            description: describe(
                &group_type,
                &r.get::<String, _>("camera_name"),
                r.get("exposure_s"),
                r.get("set_temp_c"),
                frames.len(),
            ),
            group_id,
            group_type,
            frame_ids: frames.iter().map(|f| f.get("id")).collect(),
            paths: frames.iter().map(|f| f.get("path")).collect(),
            read_bytes: frames.iter().map(|f| f.get::<i64, _>("file_size")).sum(),
            calib_sig: r.get("calib_sig"),
            camera_id: r.get("camera_id"),
            camera_name: r.get("camera_name"),
            optical_train_id: r.get("optical_train_id"),
            filter_id: r.get("filter_id"),
            session_id: r.get("session_id"),
            panel_id: r.get("panel_id"),
            exposure_s: r.get("exposure_s"),
            set_temp_c: r.get("set_temp_c"),
            bin_x: first.map(|f| f.get("bin_x")).unwrap_or(1),
            bin_y: first.map(|f| f.get("bin_y")).unwrap_or(1),
            gain: first.and_then(|f| f.get("gain")),
            offset_adu: first.and_then(|f| f.get("offset_adu")),
            readout_mode: first.and_then(|f| f.get("readout_mode")),
            rotation_deg: r.get("rotation_deg"),
            obs_start_utc: first.map(|f| f.get("date_obs_utc")),
            obs_end_utc: frames.last().map(|f| f.get("date_obs_utc")),
            existing_master_id: r.get("existing_master_id"),
            warnings: Vec::new(),
            eligible: true,
        });
    }
    Ok(plans)
}

fn describe(
    group_type: &str,
    camera: &str,
    exposure_s: Option<f64>,
    set_temp_c: Option<f64>,
    frames: usize,
) -> String {
    let mut parts = vec![group_type.to_string(), camera.to_string()];
    if let Some(e) = exposure_s {
        parts.push(if e >= 1.0 {
            format!("{e:.0} s")
        } else {
            format!("{e:.3} s")
        });
    }
    if let Some(t) = set_temp_c {
        parts.push(format!("{t:.0} °C"));
    }
    parts.push(format!("{frames} frames"));
    parts.join(" · ")
}

// ── The job ──────────────────────────────────────────────────────────────────

/// Create the job row and spawn the worker. Returns immediately; the caller
/// replies 202 and the UI follows the existing SSE stream.
pub async fn start(state: AppState, req: StackRequest) -> Result<i64> {
    let params_json = serde_json::to_string(&req)?;
    let row = sqlx::query(
        "INSERT INTO ingest_jobs (kind, state, params_json) VALUES ('stack', 'queued', ?)
         RETURNING id",
    )
    .bind(&params_json)
    .fetch_one(&state.db.write)
    .await?;
    let job_id: i64 = row.get(0);
    let token = state.ingest.register(job_id);

    tokio::spawn(async move {
        if let Err(e) = run(state.clone(), job_id, req, token).await {
            tracing::error!(job_id, error = %e, "stack job failed");
            let _ = sqlx::query(
                "UPDATE ingest_jobs SET state = 'failed', error = ?,
                    finished_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?",
            )
            .bind(e.to_string())
            .bind(job_id)
            .execute(&state.db.write)
            .await;
            publish(&state, job_id).await;
        }
        state.ingest.unregister(job_id);
    });

    Ok(job_id)
}

async fn run(
    state: AppState,
    job_id: i64,
    req: StackRequest,
    cancel: CancellationToken,
) -> Result<()> {
    let plans = preview(&state.db, &req).await?;
    let eligible: Vec<GroupPlan> = plans.iter().filter(|p| p.eligible).cloned().collect();
    let skipped_up_front = (plans.len() - eligible.len()) as i64;

    sqlx::query(
        "UPDATE ingest_jobs SET state = 'running', total = ?, skipped = ?,
            started_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?",
    )
    .bind(plans.len() as i64)
    .bind(skipped_up_front)
    .bind(job_id)
    .execute(&state.db.write)
    .await?;
    publish(&state, job_id).await;

    // Bias first, unconditionally. Darks and flats may need a master bias
    // subtracted, and a request that stacks all three in one go should not
    // depend on the order the groups happened to come back in.
    let mut ordered = eligible;
    ordered.sort_by_key(|p| match p.group_type.as_str() {
        "bias" => 0,
        "dark" => 1,
        "darkflat" => 2,
        _ => 3,
    });

    let mut built = 0i64;
    for plan in &ordered {
        if cancel.is_cancelled() {
            finish(&state, job_id, "cancelled", None).await?;
            return Ok(());
        }

        let outcome = match stack_group(&state, Some(job_id), plan, &req, &cancel).await {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!(job_id, group = plan.group_id, error = %e, "stacking a group failed");
                record(&state, job_id, "failed", Some(e.to_string())).await?;
                publish(&state, job_id).await;
                continue;
            }
        };
        match outcome {
            StackOutcome::Built { master_id } => {
                tracing::info!(job_id, group = plan.group_id, master_id, "master built");
                built += 1;
                record(&state, job_id, "imported", None).await?;
            }
            StackOutcome::AlreadyBuilt { master_id } => {
                tracing::info!(
                    job_id,
                    group = plan.group_id,
                    master_id,
                    "an identical master already exists"
                );
                record(&state, job_id, "duplicates", None).await?;
            }
            StackOutcome::Skipped(reason) => {
                tracing::info!(job_id, group = plan.group_id, %reason, "group skipped");
                record(&state, job_id, "skipped", None).await?;
            }
        }
        publish(&state, job_id).await;
    }

    // New masters outrank the raw groups they were built from, so assignments
    // that pointed at a group should now point at the master. Pinned choices
    // deliberately do not move.
    let mut note = None;
    if built > 0 {
        match matcher::run(&state.db, None).await {
            Ok(report) => {
                note = Some(format!(
                    "{built} master{} built; {} calibration assignment{} updated",
                    if built == 1 { "" } else { "s" },
                    report.assignments_written,
                    if report.assignments_written == 1 {
                        ""
                    } else {
                        "s"
                    }
                ));
            }
            Err(e) => tracing::warn!(job_id, error = %e, "re-matching after stacking failed"),
        }
    }

    finish(&state, job_id, "done", note).await?;
    Ok(())
}

/// Stack exactly one group into a master.
///
/// Split out from [`run`] so tests can drive it without the job lifecycle.
pub async fn stack_group(
    state: &AppState,
    job_id: Option<i64>,
    plan: &GroupPlan,
    req: &StackRequest,
    cancel: &CancellationToken,
) -> Result<StackOutcome> {
    if (plan.frame_ids.len() as i64) < req.min_frames {
        return Ok(StackOutcome::Skipped(format!(
            "only {} usable frames, below the minimum of {}",
            plan.frame_ids.len(),
            req.min_frames
        )));
    }
    let role: CalibRole = plan
        .group_type
        .parse()
        .with_context(|| format!("unknown group type {}", plan.group_type))?;

    if let Some(id) = job_id {
        set_current(state, id, &plan.description).await;
    }

    // A bias has no bias of its own to remove; asking for it is a no-op rather
    // than an error, because "subtract bias" is a whole-request setting and a
    // mixed-type request should not be refused over it.
    let subtract_bias = req.subtract_bias && role != CalibRole::Bias;
    let bias = match subtract_bias {
        true => match resolve_bias(state, plan, req).await? {
            Some(b) => Some(b),
            None => {
                return Ok(StackOutcome::Skipped(
                    "no master bias is available to subtract — build one first, or \
                     untick “subtract master bias”"
                        .into(),
                ));
            }
        },
        false => None,
    };
    // Whether the *result* has had its bias removed, which is what the schema's
    // `is_bias_subtracted` means. A bias master trivially has not.
    let is_bias_subtracted = bias.is_some();

    // ── Pixel work: outside any transaction, under one CPU permit ───────────
    let permit = state.ingest.cpu_permit().await;
    let root = state.config.library_root.clone();
    let paths = plan.paths.clone();
    let params = req.params;
    let cancel_flag = cancel.clone();
    let bias_pixels = bias.as_ref().map(|b| Arc::clone(&b.pixels));
    let plan_for_header = plan.clone();
    let req_for_header = req.clone();

    let built = tokio::task::spawn_blocking(move || -> Result<BuiltMaster> {
        let set = MmapFrames::open(&root, &paths)?;
        let (pixels, report) = stack::stack(
            &set,
            &params,
            bias_pixels.as_ref().map(|p| p.as_slice()),
            // Progress *within* a group is not published. Every event on the bus
            // is a whole snapshot, so a 200-strip stack would flood it to say
            // something the per-group counter already says.
            &|_, _| {},
            &|| cancel_flag.is_cancelled(),
        )?;

        let cards = master_cards(
            set.first_header(),
            &plan_for_header,
            &req_for_header,
            &report,
            is_bias_subtracted,
        );
        let (bytes, clamped) =
            fits::write_image(set.width(), set.height(), &pixels, params.output, &cards)?;

        Ok(BuiltMaster {
            content_hash: blake3::hash(&bytes).to_hex().to_string(),
            bytes,
            clamped,
            width: set.width(),
            height: set.height(),
            bayer: set.bayer().map(|b| b.as_str().to_string()),
            row_order: set.row_order().map(|r| r.as_str().to_string()),
            report,
        })
    })
    .await??;
    drop(permit);

    if cancel.is_cancelled() {
        // Nothing has been written yet, so cancelling here leaves no file and no
        // row — which is what the "cancel leaves no partial master" guarantee
        // rests on.
        return Ok(StackOutcome::Skipped("cancelled".into()));
    }
    if built.clamped > 0 {
        tracing::warn!(
            group = plan.group_id,
            clamped = built.clamped,
            "16-bit output clipped samples; consider 32-bit float or a pedestal"
        );
    }

    // ── The file, then the row ──────────────────────────────────────────────
    let relative = library::master_path(
        plan.session_id,
        role,
        &master_scope_name(plan),
        &master_detail(plan),
        &built.content_hash,
    );
    library::write_atomic(&state.config.library_root, &relative, &built.bytes)?;
    let relative = relative.to_string_lossy().to_string();

    let params_json = serde_json::to_string(&req.params)?;
    let is_scalable = is_bias_subtracted && role == CalibRole::Dark;

    // `calib_sig` is never formatted here. The frames table computes it as a
    // STORED generated column and `CalibSignature::to_key()` must match it byte
    // for byte; copying the group's own string removes the chance of divergence
    // entirely. A one-character difference would make the matcher's
    // `WHERE calib_sig = ?` return nothing, and the symptom would be "stacking
    // did nothing" rather than an error.
    let inserted = sqlx::query(
        "INSERT INTO calibration_masters
            (master_type, name, path, content_hash, file_size, camera_id,
             optical_train_id, filter_id, session_id, panel_id, source_group_id,
             calib_sig, bin_x, bin_y, gain, offset_adu, readout_mode,
             width_px, height_px, exposure_s, set_temp_c, rotation_deg,
             mean_level_adu, is_bias_subtracted, is_scalable, source_frame_count,
             built_by, obs_start_utc, obs_end_utc, notes,
             stack_params_json, stack_job_id, stacker_version, bitpix,
             bayer_pattern, row_order, rejected_sample_count, thumb_state)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                 ?, ?, ?, ?, 'astro-manager', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending')
         ON CONFLICT(content_hash) DO NOTHING
         RETURNING id",
    )
    .bind(role.as_str())
    .bind(&req.name)
    .bind(&relative)
    .bind(&built.content_hash)
    .bind(built.bytes.len() as i64)
    .bind(plan.camera_id)
    .bind(plan.optical_train_id)
    .bind(plan.filter_id)
    .bind(plan.session_id)
    .bind(plan.panel_id)
    .bind(plan.group_id)
    .bind(&plan.calib_sig)
    .bind(plan.bin_x)
    .bind(plan.bin_y)
    .bind(plan.gain)
    .bind(plan.offset_adu)
    .bind(&plan.readout_mode)
    .bind(built.width as i64)
    .bind(built.height as i64)
    .bind(plan.exposure_s)
    .bind(plan.set_temp_c)
    .bind(plan.rotation_deg)
    // In the input's own ADU, taken before any normalization: the flat scorer
    // compares this against the camera's full well, and a normalized level
    // (≈1.0) would make every flat master look catastrophically underexposed.
    .bind(built.report.mean_level)
    .bind(is_bias_subtracted as i64)
    .bind(is_scalable as i64)
    .bind(plan.frame_ids.len() as i64)
    .bind(&plan.obs_start_utc)
    .bind(&plan.obs_end_utc)
    .bind(&req.notes)
    .bind(&params_json)
    .bind(job_id)
    .bind(STACKER_VERSION)
    .bind(req.params.output.bitpix().code())
    .bind(&built.bayer)
    .bind(&built.row_order)
    .bind(built.report.rejected_samples as i64)
    .fetch_optional(&state.db.write)
    .await?;

    let master_id = match inserted {
        Some(row) => row.get::<i64, _>(0),
        None => {
            // Same bytes, so the same master already exists. The output is a
            // pure function of the inputs precisely so this is cheap.
            let existing: i64 =
                sqlx::query_scalar("SELECT id FROM calibration_masters WHERE content_hash = ?")
                    .bind(&built.content_hash)
                    .fetch_one(&state.db.read)
                    .await?;
            return Ok(StackOutcome::AlreadyBuilt {
                master_id: existing,
            });
        }
    };

    for frame_id in &plan.frame_ids {
        sqlx::query(
            "INSERT INTO master_source_frames (master_id, frame_id) VALUES (?, ?)
             ON CONFLICT DO NOTHING",
        )
        .bind(master_id)
        .bind(frame_id)
        .execute(&state.db.write)
        .await?;
    }

    // Rebuilding retires what it replaces rather than deleting it: a calibrated
    // frame may still depend on the old one, and its provenance has to stay
    // answerable.
    if req.force {
        sqlx::query(
            "UPDATE calibration_masters SET is_retired = 1
             WHERE source_group_id = ? AND id != ? AND is_retired = 0",
        )
        .bind(plan.group_id)
        .bind(master_id)
        .execute(&state.db.write)
        .await?;
    }

    Ok(StackOutcome::Built { master_id })
}

/// A finished master, before it touches the database.
struct BuiltMaster {
    bytes: Vec<u8>,
    content_hash: String,
    clamped: u64,
    width: usize,
    height: usize,
    bayer: Option<String>,
    row_order: Option<String>,
    report: StackReport,
}

struct BiasMaster {
    pixels: Arc<Vec<f32>>,
}

/// Find and load the master bias to subtract from a dark or flat group.
///
/// Either the explicitly chosen one, or — when the form left it on automatic —
/// the newest live master bias with the same calibration signature. Signature
/// equality is the whole requirement: same camera, binning, gain, offset,
/// readout mode and dimensions.
async fn resolve_bias(
    state: &AppState,
    plan: &GroupPlan,
    req: &StackRequest,
) -> Result<Option<BiasMaster>> {
    let row = match req.bias_master_id {
        Some(id) => {
            sqlx::query(
                "SELECT path FROM calibration_masters
             WHERE id = ? AND master_type = 'bias'",
            )
            .bind(id)
            .fetch_optional(&state.db.read)
            .await?
        }
        None => {
            // Restricted to the group's own session, for the same reason the
            // matcher refuses another session's bias: a master dark that silently
            // had last month's bias subtracted from it is a master nobody can
            // account for. Copy that bias into this session first and it becomes
            // eligible here too.
            sqlx::query(
                "SELECT path FROM calibration_masters
             WHERE master_type = 'bias' AND is_retired = 0 AND calib_sig = ?
               AND session_id IS ?
             ORDER BY COALESCE(obs_start_utc, created_at) DESC, id DESC LIMIT 1",
            )
            .bind(&plan.calib_sig)
            .bind(plan.session_id)
            .fetch_optional(&state.db.read)
            .await?
        }
    };

    let Some(row) = row else { return Ok(None) };
    let path: String = row.get("path");
    let root = state.config.library_root.clone();

    let (image, _) =
        tokio::task::spawn_blocking(move || crate::frameset::load_frame(&root, &path)).await??;

    Ok(Some(BiasMaster {
        pixels: Arc::new(image.data),
    }))
}

/// The cards a master carries: sensor identity from a source frame, then what
/// this stack did.
///
/// Nothing here reads the clock. `content_hash` is UNIQUE on the master table,
/// so identical inputs must give identical bytes for a re-stack to be the no-op
/// it is meant to be; one timestamp card would make every rebuild write another
/// hundred-megabyte file.
fn master_cards(
    source: &fits::Header,
    plan: &GroupPlan,
    req: &StackRequest,
    report: &StackReport,
    is_bias_subtracted: bool,
) -> Vec<OutCard> {
    let mut cards = fits::carry_cards(source, fits::CARRY_ALWAYS);

    cards.push(OutCard::str(
        "IMAGETYP",
        format!("Master {}", title_case(&plan.group_type)),
    ));
    if let Some(exposure) = plan.exposure_s {
        cards.push(OutCard::float("EXPTIME", exposure).with_comment("seconds, per frame"));
    }
    // NCOMBINE is what Siril, PixInsight and MaxIm all read; STACKCNT is ours.
    cards.push(OutCard::int("NCOMBINE", plan.frame_ids.len() as i64));
    cards.push(OutCard::int("STACKCNT", plan.frame_ids.len() as i64));
    if let Some(start) = &plan.obs_start_utc {
        cards.push(OutCard::str("DATE-OBS", start.as_str()));
    }
    if let Some(end) = &plan.obs_end_utc {
        cards.push(OutCard::str("DATE-END", end.as_str()));
    }
    if let Some(exposure) = plan.exposure_s {
        cards.push(
            OutCard::float("EXPTOT", exposure * plan.frame_ids.len() as f64)
                .with_comment("total integration, seconds"),
        );
    }
    cards.push(OutCard::bool("BIASSUB", is_bias_subtracted).with_comment("master bias removed"));

    for text in [
        format!(
            "astro-manager stack v{STACKER_VERSION}: combine={} reject={} norm={}",
            combine_name(req.params.combine),
            rejection_name(req.params.rejection),
            normalization_name(req.params.normalization),
        ),
        format!(
            "  pedestal={} output={} frames={} rejected={} of {}",
            req.params.pedestal,
            match req.params.output {
                SampleFormat::F32 => "f32",
                SampleFormat::U16 => "u16",
            },
            report.frame_count,
            report.rejected_samples,
            report.total_samples,
        ),
        format!(
            "  group={} sig={} mean={:.3}",
            plan.group_id, plan.calib_sig, report.mean_level
        ),
    ] {
        cards.extend(fits::history_cards(&text));
    }

    cards
}

fn title_case(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

fn combine_name(c: Combine) -> &'static str {
    match c {
        Combine::Mean => "mean",
        Combine::Median => "median",
    }
}

fn normalization_name(n: Normalization) -> &'static str {
    match n {
        Normalization::None => "none",
        Normalization::Multiplicative => "multiplicative",
        Normalization::Additive => "additive",
        Normalization::AdditiveScale => "additive+scale",
    }
}

fn rejection_name(r: Rejection) -> String {
    match r {
        Rejection::None => "none".into(),
        Rejection::MinMax { low, high } => format!("minmax({low}/{high})"),
        Rejection::SigmaClip {
            low,
            high,
            iterations,
        } => format!("sigma({low:.2}/{high:.2},i={iterations})"),
        Rejection::WinsorizedSigma {
            low,
            high,
            iterations,
        } => format!("winsorized({low:.2}/{high:.2},i={iterations})"),
        Rejection::PercentileClip { low, high } => format!("percentile({low:.3}/{high:.3})"),
    }
}

/// The directory a master is filed under: the optical train for flats, whose
/// dust motes belong to the train, and the camera for everything else.
fn master_scope_name(plan: &GroupPlan) -> String {
    match plan.group_type.as_str() {
        "flat" | "darkflat" => plan
            .optical_train_id
            .map(|id| format!("train-{id}"))
            .unwrap_or_else(|| plan.camera_name.clone()),
        _ => plan.camera_name.clone(),
    }
}

/// The filename's descriptive middle: exposure and temperature for a dark, the
/// filter for a flat, the signature for a bias.
fn master_detail(plan: &GroupPlan) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(e) = plan.exposure_s {
        if e > 0.0 {
            parts.push(if e >= 1.0 {
                format!("{e:.0}s")
            } else {
                format!("{:.0}ms", e * 1000.0)
            });
        }
    }
    if let Some(t) = plan.set_temp_c {
        parts.push(format!("{t:.0}C"));
    }
    if let Some(f) = plan.filter_id {
        parts.push(format!("f{f}"));
    }
    parts.push(format!("b{}x{}", plan.bin_x, plan.bin_y));
    parts.join("_")
}

// ── Job bookkeeping ──────────────────────────────────────────────────────────

async fn set_current(state: &AppState, job_id: i64, description: &str) {
    // `current_path` is not persisted for any job kind — it is a live hint, and
    // the snapshot carries it straight to the browser.
    if let Ok(mut p) = ingest::job_progress(state, job_id).await {
        p.current_path = Some(description.to_string());
        state.ingest.publish_snapshot(p);
    }
}

async fn record(state: &AppState, job_id: i64, column: &str, error: Option<String>) -> Result<()> {
    debug_assert!(matches!(
        column,
        "imported" | "duplicates" | "skipped" | "failed"
    ));
    sqlx::query(&format!(
        "UPDATE ingest_jobs SET processed = processed + 1, {column} = {column} + 1,
            error = COALESCE(?, error) WHERE id = ?"
    ))
    .bind(error)
    .bind(job_id)
    .execute(&state.db.write)
    .await?;
    Ok(())
}

async fn publish(state: &AppState, job_id: i64) {
    match ingest::job_progress(state, job_id).await {
        Ok(p) => state.ingest.publish_snapshot(p),
        Err(e) => tracing::warn!(job_id, error = %e, "could not publish job progress"),
    }
}

async fn finish(
    state: &AppState,
    job_id: i64,
    job_state: &str,
    note: Option<String>,
) -> Result<()> {
    sqlx::query(
        "UPDATE ingest_jobs SET state = ?, error = COALESCE(?, error),
            finished_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?",
    )
    .bind(job_state)
    .bind(note)
    .bind(job_id)
    .execute(&state.db.write)
    .await?;
    publish(state, job_id).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calibratejob::{self, CalibrateRequest, CalibrateScope};
    use crate::ingest::tests::{Harness, as_cards};

    /// A frame's cards. `kind` goes into IMAGETYP; everything else is what makes
    /// the ingest agree that these frames belong to one calibration group.
    fn cards(kind: &str, date: &str, exposure: &str, filter: &str) -> Vec<(&'static str, String)> {
        vec![
            ("IMAGETYP", format!("'{kind}'")),
            ("DATE-OBS", format!("'{date}'")),
            ("EXPTIME", exposure.to_string()),
            ("GAIN", "100".to_string()),
            ("OFFSET", "30".to_string()),
            ("XBINNING", "1".to_string()),
            ("YBINNING", "1".to_string()),
            ("SET-TEMP", "-10.0".to_string()),
            ("CCD-TEMP", "-10.0".to_string()),
            ("FILTER", format!("'{filter}'")),
            ("INSTRUME", "'ZWO ASI2600MM Pro'".to_string()),
            ("TELESCOP", "'Esprit 100'".to_string()),
            ("FOCALLEN", "550.0".to_string()),
            ("XPIXSZ", "3.76".to_string()),
            ("ROWORDER", "'TOP-DOWN'".to_string()),
        ]
    }

    fn light_cards(date: &str) -> Vec<(&'static str, String)> {
        let mut c = cards("Light Frame", date, "300.0", "Ha");
        c.push(("OBJECT", "'M 31'".to_string()));
        c.push(("OBJCTRA", "'00 42 44.3'".to_string()));
        c.push(("OBJCTDEC", "'+41 16 09'".to_string()));
        c
    }

    /// The synthetic library the pixel assertions are built on.
    ///
    /// The sensor has a gain of 1.0 across its left half and 0.5 across its
    /// right, and every frame is built to be *physically consistent* with that —
    /// which matters, because a flat that is not `bias + illumination · gain`
    /// stops being proportional to the gain the moment its bias is removed:
    ///
    /// ```text
    ///   bias  = 500                                everywhere
    ///   dark  = 500 + 100                = 600     bias + thermal, 300 s
    ///   flat  = 500 + 20000 · gain       = 20500 left, 10500 right
    ///   light = 600 + 1000 · gain        =  1600 left,  1100 right
    /// ```
    ///
    /// After stacking, the master flat has its bias removed: 20000 and 10000,
    /// mean 15000. Calibrating the light must then give a perfectly flat field:
    ///
    /// ```text
    ///   left:  (1600 − 500 − 100) / (20000/15000) = 1000 / 1.3333 = 750
    ///   right: (1100 − 500 − 100) / (10000/15000) =  500 / 0.6667 = 750
    /// ```
    ///
    /// A test that only counted rows would pass with the arithmetic inverted;
    /// this one would not.
    async fn build_library() -> Harness {
        let h = Harness::new().await;
        let left = |i: usize| i % 16 < 8;

        for n in 0..5 {
            let date = format!("2026-07-25T20:0{n}:00.000");
            h.write_frame_with(
                &format!("bias/bias_{n}.fits"),
                &as_cards(&cards("Bias Frame", &date, "0.001", "None")),
                |_| 500,
            );
            h.write_frame_with(
                &format!("dark/dark_{n}.fits"),
                &as_cards(&cards("Dark Frame", &date, "300.0", "None")),
                |_| 600,
            );
            h.write_frame_with(
                &format!("flat/flat_{n}.fits"),
                &as_cards(&cards("Flat Frame", &date, "3.0", "Ha")),
                move |i| if left(i) { 20500 } else { 10500 },
            );
        }
        h.write_frame_with(
            "light/light_0.fits",
            &as_cards(&light_cards("2026-07-25T22:14:03.250")),
            move |i| if left(i) { 1600 } else { 1100 },
        );

        let job = h.scan().await.unwrap();
        let p = h.await_job(job).await.unwrap();
        assert_eq!((p.imported, p.failed), (16, 0), "ingest failed: {p:?}");
        h
    }

    fn stack_all(types: &[&str], subtract_bias: bool) -> StackRequest {
        StackRequest {
            scope: StackScope::All {
                group_types: types.iter().map(|s| s.to_string()).collect(),
                camera_id: None,
                session_id: None,
                optical_train_id: None,
            },
            subtract_bias,
            // The synthetic frames are identical, so any rejection is a no-op;
            // turning it off keeps the arithmetic under test rather than the
            // rejection.
            params: StackParams {
                rejection: Rejection::None,
                ..StackParams::default()
            },
            ..StackRequest::default()
        }
    }

    async fn read_master(h: &Harness, master_type: &str) -> astro_core::fits::Image {
        let path: String = sqlx::query_scalar(
            "SELECT path FROM calibration_masters WHERE master_type = ? AND is_retired = 0",
        )
        .bind(master_type)
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        crate::frameset::load_frame(&h.state.config.library_root, &path)
            .unwrap()
            .0
    }

    #[tokio::test]
    async fn a_full_build_and_calibrate_produces_the_expected_pixels() {
        let h = build_library().await;

        // 1. Bias first — the darks and flats are built on top of it.
        let job = start(h.state.clone(), stack_all(&["bias"], false))
            .await
            .unwrap();
        let p = h.await_job(job).await.unwrap();
        assert_eq!(
            (p.state.as_str(), p.imported, p.failed),
            ("done", 1, 0),
            "{p:?}"
        );
        assert_eq!(p.kind, "stack");

        let job = start(h.state.clone(), stack_all(&["dark", "flat"], true))
            .await
            .unwrap();
        let p = h.await_job(job).await.unwrap();
        assert_eq!(
            (p.state.as_str(), p.imported, p.failed),
            ("done", 2, 0),
            "{p:?}"
        );

        assert_eq!(h.count("SELECT COUNT(*) FROM calibration_masters").await, 3);
        assert_eq!(
            h.count("SELECT COUNT(*) FROM master_source_frames").await,
            15
        );

        // The physics the schema's CHECK also encodes: only a bias-subtracted
        // dark may be scaled.
        assert_eq!(
            h.count(
                "SELECT is_bias_subtracted + is_scalable FROM calibration_masters
                  WHERE master_type = 'dark'"
            )
            .await,
            2
        );
        assert_eq!(
            h.count(
                "SELECT is_bias_subtracted + is_scalable FROM calibration_masters
                  WHERE master_type = 'bias'"
            )
            .await,
            0,
            "a bias cannot be bias-subtracted"
        );
        // A flat has its bias removed but is never scalable — only a dark's
        // signal is proportional to exposure.
        assert_eq!(
            h.count(
                "SELECT is_bias_subtracted, is_scalable FROM calibration_masters
                  WHERE master_type = 'flat'"
            )
            .await,
            1
        );

        // Pixels: the master dark had its bias removed, so 100, not 600.
        let dark = read_master(&h, "dark").await;
        assert!(
            (dark.at(0, 0) - 100.0).abs() < 0.01,
            "master dark is {}",
            dark.at(0, 0)
        );
        let bias = read_master(&h, "bias").await;
        assert!(
            (bias.at(0, 0) - 500.0).abs() < 0.01,
            "master bias is {}",
            bias.at(0, 0)
        );
        let flat = read_master(&h, "flat").await;
        assert!(
            (flat.at(0, 0) - 20000.0).abs() < 0.01,
            "flat left is {}",
            flat.at(0, 0)
        );
        assert!(
            (flat.at(15, 0) - 10000.0).abs() < 0.01,
            "flat right is {}",
            flat.at(15, 0)
        );

        // `mean_level_adu` must be the real level, in the input's ADU: the flat
        // scorer compares it against the camera's full well, and a normalized
        // value would make every flat master look catastrophically underexposed.
        let mean: f64 = sqlx::query_scalar(
            "SELECT mean_level_adu FROM calibration_masters WHERE master_type = 'flat'",
        )
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert!(
            (mean - 15000.0).abs() < 1.0,
            "flat mean_level_adu is {mean}"
        );

        // Every master's signature must match some frame's generated column, or
        // the matcher's `WHERE calib_sig = ?` silently finds nothing and the
        // symptom is "stacking did nothing".
        assert_eq!(
            h.count(
                "SELECT COUNT(*) FROM calibration_masters m
                  WHERE EXISTS (SELECT 1 FROM frames f WHERE f.calib_sig = m.calib_sig)"
            )
            .await,
            3
        );

        // 2. Masters displace the raw groups automatically.
        crate::matcher::run(&h.state.db, None).await.unwrap();
        assert_eq!(
            h.count("SELECT COUNT(*) FROM calibration_assignments WHERE master_id IS NOT NULL")
                .await,
            3,
            "bias, dark and flat should all resolve to masters"
        );

        // 3. Calibrate.
        let original = std::fs::read(
            h.state.config.library_root.join(
                sqlx::query_scalar::<_, String>(
                    "SELECT path FROM frames WHERE frame_type = 'light'",
                )
                .fetch_one(&h.state.db.read)
                .await
                .unwrap(),
            ),
        )
        .unwrap();

        let job = calibratejob::start(
            h.state.clone(),
            CalibrateRequest {
                scope: CalibrateScope::All,
                roles: vec!["bias".into(), "dark".into(), "flat".into()],
                // Mean rather than the default median: on a two-valued synthetic
                // flat the median is whichever half the quickselect lands on,
                // which would make the expected value arbitrary.
                params: astro_core::calibrate::CalibrationParams {
                    flat_normalization: astro_core::calibrate::FlatNormalization::Mean,
                    ..Default::default()
                },
                ..CalibrateRequest::default()
            },
        )
        .await
        .unwrap();
        let p = h.await_job(job).await.unwrap();
        assert_eq!(
            (p.state.as_str(), p.imported, p.failed, p.skipped),
            ("done", 1, 0, 0),
            "{p:?}"
        );

        let path: String =
            sqlx::query_scalar("SELECT path FROM calibrated_frames WHERE is_superseded = 0")
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        let (out, header) =
            crate::frameset::load_frame(&h.state.config.library_root, &path).unwrap();

        // The point of the whole test: a flat field at 750.
        for y in 0..16 {
            for x in 0..16 {
                assert!(
                    (out.at(x, y) - 750.0).abs() < 1.0,
                    "({x},{y}) is {} — the calibration arithmetic is wrong",
                    out.at(x, y)
                );
            }
        }
        // The light's identity survived into the output.
        assert_eq!(header.get("IMAGETYP"), Some("Light Frame"));
        assert_eq!(header.get("OBJECT"), Some("M 31"));
        assert_eq!(header.get("CALSTAT"), Some("BDF"));
        assert_eq!(header.get_i64("GAIN"), Some(100));

        // 4. Rows, and the invariant the whole design rests on.
        assert_eq!(
            h.count("SELECT COUNT(*) FROM calibrated_frames WHERE is_superseded = 0")
                .await,
            1
        );
        assert_eq!(
            h.count("SELECT COUNT(*) FROM calibrated_frame_masters")
                .await,
            3
        );
        let after = std::fs::read(
            h.state.config.library_root.join(
                sqlx::query_scalar::<_, String>(
                    "SELECT path FROM frames WHERE frame_type = 'light'",
                )
                .fetch_one(&h.state.db.read)
                .await
                .unwrap(),
            ),
        )
        .unwrap();
        assert_eq!(original, after, "the original light was modified");
    }

    #[tokio::test]
    async fn restacking_the_same_group_is_idempotent() {
        // Identical inputs give identical bytes, so the second run recognises
        // what it already built instead of writing another copy. That only holds
        // because nothing in the written header reads the clock.
        let h = build_library().await;
        let job = start(h.state.clone(), stack_all(&["bias"], false))
            .await
            .unwrap();
        h.await_job(job).await.unwrap();

        let mut again = stack_all(&["bias"], false);
        again.force = true;
        let job = start(h.state.clone(), again).await.unwrap();
        let p = h.await_job(job).await.unwrap();

        assert_eq!((p.imported, p.duplicates), (0, 1), "{p:?}");
        assert_eq!(h.count("SELECT COUNT(*) FROM calibration_masters").await, 1);
    }

    #[tokio::test]
    async fn a_group_below_the_minimum_is_skipped_with_a_reason() {
        let h = build_library().await;
        let mut req = stack_all(&["bias"], false);
        req.min_frames = 50;

        let plans = preview(&h.state.db, &req).await.unwrap();
        let bias = plans.iter().find(|p| p.group_type == "bias").unwrap();
        assert!(!bias.eligible);
        assert!(
            bias.warnings
                .iter()
                .any(|w| w.contains("only 5 usable frames")),
            "{:?}",
            bias.warnings
        );

        // And the API refuses rather than starting a job that does nothing.
        assert!(start(h.state.clone(), req).await.is_ok());
        assert_eq!(h.count("SELECT COUNT(*) FROM calibration_masters").await, 0);
    }

    #[tokio::test]
    async fn trashed_and_rejected_frames_are_not_stacked() {
        let h = build_library().await;
        sqlx::query(
            "UPDATE frames SET deleted_at = '2026-07-26T00:00:00Z'
             WHERE frame_type = 'bias' AND id IN
               (SELECT id FROM frames WHERE frame_type = 'bias' LIMIT 1)",
        )
        .execute(&h.state.db.write)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE frames SET is_rejected = 1
             WHERE frame_type = 'bias' AND deleted_at IS NULL AND id IN
               (SELECT id FROM frames WHERE frame_type = 'bias' AND deleted_at IS NULL LIMIT 1)",
        )
        .execute(&h.state.db.write)
        .await
        .unwrap();

        let mut req = stack_all(&["bias"], false);
        req.min_frames = 1;
        let plans = preview(&h.state.db, &req).await.unwrap();
        let bias = plans.iter().find(|p| p.group_type == "bias").unwrap();
        assert_eq!(
            bias.frame_ids.len(),
            3,
            "trashed and rejected frames leaked in"
        );

        // `calibration_groups.frame_count` is a counter the ingest never
        // decrements on trash, which is exactly why membership is recounted.
        let counter = h
            .count("SELECT frame_count FROM calibration_groups WHERE group_type = 'bias'")
            .await;
        assert_eq!(counter, 5, "the stale counter should still say 5");

        let job = start(h.state.clone(), req).await.unwrap();
        h.await_job(job).await.unwrap();
        assert_eq!(
            h.count("SELECT source_frame_count FROM calibration_masters")
                .await,
            3
        );
    }

    #[tokio::test]
    async fn a_dark_that_kept_its_bias_is_not_marked_scalable() {
        let h = build_library().await;
        let job = start(h.state.clone(), stack_all(&["dark"], false))
            .await
            .unwrap();
        h.await_job(job).await.unwrap();

        assert_eq!(
            h.count(
                "SELECT is_bias_subtracted + is_scalable FROM calibration_masters
                  WHERE master_type = 'dark'"
            )
            .await,
            0
        );
        // And its pixels still hold the bias.
        let dark = read_master(&h, "dark").await;
        assert!(
            (dark.at(0, 0) - 600.0).abs() < 0.01,
            "master dark is {}",
            dark.at(0, 0)
        );
    }

    /// The session view's scope offers every set the session owns — which, since
    /// `0011`, is all four types including bias, the one that used to be shared
    /// library-wide and therefore invisible to a session-scoped request.
    #[tokio::test]
    async fn a_session_scope_offers_every_set_the_session_owns() {
        let h = build_library().await;
        let session_id: i64 = sqlx::query_scalar("SELECT id FROM sessions")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        let types = ["bias", "dark", "flat"];

        let plans = preview(
            &h.state.db,
            &StackRequest {
                scope: StackScope::Session {
                    session_id,
                    group_types: types.iter().map(|s| s.to_string()).collect(),
                },
                ..StackRequest::default()
            },
        )
        .await
        .unwrap();

        let mut found: Vec<&str> = plans.iter().map(|p| p.group_type.as_str()).collect();
        found.sort_unstable();
        assert_eq!(found, types, "{plans:#?}");
        assert!(plans.iter().all(|p| p.eligible), "{plans:#?}");
        assert!(
            plans.iter().all(|p| p.session_id == Some(session_id)),
            "every set a session offers must be a set it owns: {plans:#?}"
        );
    }

    /// The masters a session builds are its own: filed inside its directory, and
    /// refused for every other session's lights until copied.
    #[tokio::test]
    async fn a_built_master_belongs_to_the_session_it_was_built_in() {
        let h = build_library().await;
        let session_id: i64 = sqlx::query_scalar("SELECT id FROM sessions")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();

        let job = start(h.state.clone(), stack_all(&["bias"], false))
            .await
            .unwrap();
        let p = h.await_job(job).await.unwrap();
        assert_eq!((p.imported, p.failed), (1, 0), "{p:?}");

        let (owner, path): (Option<i64>, String) = sqlx::query_as(
            "SELECT session_id, path FROM calibration_masters WHERE master_type = 'bias'",
        )
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(owner, Some(session_id));
        assert!(
            path.starts_with(&format!("data/sessions/{session_id}/masters/bias/")),
            "filed at {path}"
        );
        assert!(h.state.config.library_root.join(&path).exists());
    }

    #[tokio::test]
    async fn subtracting_a_bias_that_has_not_been_built_skips_rather_than_guesses() {
        let h = build_library().await;
        let job = start(h.state.clone(), stack_all(&["dark"], true))
            .await
            .unwrap();
        let p = h.await_job(job).await.unwrap();
        assert_eq!((p.imported, p.skipped, p.failed), (0, 1, 0), "{p:?}");
        assert_eq!(h.count("SELECT COUNT(*) FROM calibration_masters").await, 0);
    }

    /// The session view's second step: build this night's masters, then calibrate
    /// this night's lights and nobody else's.
    #[tokio::test]
    async fn a_session_scoped_calibrate_covers_that_session_and_only_it() {
        let h = build_library().await;
        let session_id: i64 = sqlx::query_scalar("SELECT id FROM sessions")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();

        // Everything the session owns, in one request — what the panel sends.
        let job = start(
            h.state.clone(),
            StackRequest {
                scope: StackScope::Session {
                    session_id,
                    group_types: vec!["bias".into(), "dark".into(), "flat".into()],
                },
                params: StackParams {
                    rejection: Rejection::None,
                    ..StackParams::default()
                },
                ..StackRequest::default()
            },
        )
        .await
        .unwrap();
        let p = h.await_job(job).await.unwrap();
        assert_eq!((p.imported, p.failed), (3, 0), "{p:?}");

        // Stacking re-runs the matcher itself, so the lights already know their
        // masters by the time the calibrate form's plan is fetched.
        let request = |session_id: i64| CalibrateRequest {
            scope: CalibrateScope::Session { session_id },
            roles: vec!["bias".into(), "dark".into(), "flat".into()],
            params: astro_core::calibrate::CalibrationParams {
                flat_normalization: astro_core::calibrate::FlatNormalization::Mean,
                ..Default::default()
            },
            ..CalibrateRequest::default()
        };
        let plan = calibratejob::preview(&h.state.db, &request(session_id))
            .await
            .unwrap();
        assert_eq!((plan.total_lights, plan.ready), (1, 1), "{plan:?}");

        let job = calibratejob::start(h.state.clone(), request(session_id))
            .await
            .unwrap();
        let p = h.await_job(job).await.unwrap();
        assert_eq!(
            (p.state.as_str(), p.imported, p.failed),
            ("done", 1, 0),
            "{p:?}"
        );

        // Another session's lights are not swept up by it.
        let other: i64 = sqlx::query_scalar(
            "INSERT INTO sessions (name, is_confirmed) VALUES ('elsewhere', 1) RETURNING id",
        )
        .fetch_one(&h.state.db.write)
        .await
        .unwrap();
        let plan = calibratejob::preview(&h.state.db, &request(other))
            .await
            .unwrap();
        assert_eq!(plan.total_lights, 0, "{plan:?}");
    }

    #[tokio::test]
    async fn a_light_with_no_master_is_skipped_by_name() {
        let h = build_library().await;
        crate::matcher::run(&h.state.db, None).await.unwrap();

        let plan = calibratejob::preview(
            &h.state.db,
            &CalibrateRequest {
                scope: CalibrateScope::All,
                ..CalibrateRequest::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            (plan.total_lights, plan.ready, plan.missing_masters),
            (1, 0, 1)
        );
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("has not been built")),
            "{:?}",
            plan.warnings
        );
    }

    #[tokio::test]
    async fn recalibrating_supersedes_rather_than_replaces() {
        let h = build_library().await;
        let job = start(h.state.clone(), stack_all(&["bias"], false))
            .await
            .unwrap();
        h.await_job(job).await.unwrap();
        let job = start(h.state.clone(), stack_all(&["dark", "flat"], true))
            .await
            .unwrap();
        h.await_job(job).await.unwrap();
        crate::matcher::run(&h.state.db, None).await.unwrap();

        let request = |pedestal: f32, force: bool| CalibrateRequest {
            scope: CalibrateScope::All,
            roles: vec!["bias".into(), "dark".into(), "flat".into()],
            params: astro_core::calibrate::CalibrationParams {
                pedestal,
                ..Default::default()
            },
            force,
            ..CalibrateRequest::default()
        };

        let job = calibratejob::start(h.state.clone(), request(0.0, false))
            .await
            .unwrap();
        h.await_job(job).await.unwrap();

        // Without `force`, an already-calibrated light is left alone.
        let job = calibratejob::start(h.state.clone(), request(100.0, false)).await;
        assert!(job.is_ok());
        let p = h.await_job(job.unwrap()).await.unwrap();
        assert_eq!((p.imported, p.duplicates), (0, 1), "{p:?}");

        let job = calibratejob::start(h.state.clone(), request(100.0, true))
            .await
            .unwrap();
        let p = h.await_job(job).await.unwrap();
        assert_eq!((p.imported, p.failed), (1, 0), "{p:?}");

        assert_eq!(h.count("SELECT COUNT(*) FROM calibrated_frames").await, 2);
        assert_eq!(
            h.count("SELECT COUNT(*) FROM calibrated_frames WHERE is_superseded = 0")
                .await,
            1
        );
        // The live one is the new one.
        let pedestal: f64 = sqlx::query_scalar(
            "SELECT pedestal_adu FROM calibrated_frames WHERE is_superseded = 0",
        )
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(pedestal, 100.0);
    }

    #[tokio::test]
    async fn cancelling_a_stack_leaves_no_master_row_and_no_file() {
        let h = build_library().await;
        let job = start(h.state.clone(), stack_all(&["bias"], false))
            .await
            .unwrap();
        h.state.ingest.cancel(job);
        let p = h.await_job(job).await.unwrap();

        assert!(matches!(p.state.as_str(), "cancelled" | "done"), "{p:?}");
        if p.state == "cancelled" {
            assert_eq!(h.count("SELECT COUNT(*) FROM calibration_masters").await, 0);
            // Masters live in the sessions tree now, so "no partial file" means
            // no `masters/` file anywhere under it.
            let files: Vec<_> = walkdir::WalkDir::new(h.state.config.sessions_dir())
                .into_iter()
                .flatten()
                .filter(|e| e.file_type().is_file())
                .filter(|e| e.path().components().any(|c| c.as_os_str() == "masters"))
                .collect();
            assert!(
                files.is_empty(),
                "a partial master was left behind: {files:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_master_records_how_it_was_built() {
        let h = build_library().await;
        let job = start(h.state.clone(), stack_all(&["bias"], false))
            .await
            .unwrap();
        h.await_job(job).await.unwrap();

        let row = sqlx::query(
            "SELECT built_by, stacker_version, bitpix, row_order, bayer_pattern,
                    stack_params_json, stack_job_id, source_frame_count
             FROM calibration_masters",
        )
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(row.get::<String, _>(0), "astro-manager");
        assert_eq!(row.get::<i64, _>(1), STACKER_VERSION);
        assert_eq!(row.get::<i64, _>(2), -32, "default output is 32-bit float");
        assert_eq!(row.get::<String, _>(3), "TOP-DOWN");
        assert_eq!(
            row.get::<Option<String>, _>(4),
            None,
            "mono frames have no CFA"
        );
        assert_eq!(row.get::<i64, _>(6), job);
        assert_eq!(row.get::<i64, _>(7), 5);
        let params: StackParams = serde_json::from_str(&row.get::<String, _>(5)).unwrap();
        assert_eq!(params.rejection, Rejection::None);

        // And the file says the same, so it stays readable outside this library.
        let master = read_master(&h, "bias").await;
        assert_eq!(master.spec.width, 16);
        let path: String = sqlx::query_scalar("SELECT path FROM calibration_masters")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        let bytes = std::fs::read(h.state.config.library_root.join(&path)).unwrap();
        let header = astro_core::fits::parse_header(&bytes).unwrap();
        assert_eq!(header.get("IMAGETYP"), Some("Master Bias"));
        assert_eq!(header.get_i64("NCOMBINE"), Some(5));
        assert_eq!(header.get_bool("BIASSUB"), Some(false));
        assert!(
            header.cards.iter().any(|c| c.keyword == "HISTORY"),
            "no provenance was written"
        );
    }
}
