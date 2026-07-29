//! Applying assigned masters to lights, producing calibrated FITS.
//!
//! # What decides which masters are used
//!
//! Nothing here. The matcher has already written `calibration_assignments`, with
//! its scoring rules and its explanations, and this module only reads them. An
//! assignment pointing at a `group_id` rather than a `master_id` means "the
//! matcher's best option is still a raw set" — no master has been stacked for it
//! — and that light is skipped by name rather than silently calibrated with
//! something else.
//!
//! # The original is never touched
//!
//! A calibrated light is a new file with its own content hash, in a tree
//! parallel to `data/sessions`. That is not tidiness: `content_hash` is the
//! identity that `frame_path` and `thumb_path` are both derived from, so
//! modifying a frame in place would invalidate its own location.
//!
//! # Why masters are cached
//!
//! Lights are processed grouped by calibration signature, and the last few
//! decoded masters are kept. A session of 300 lights shares three masters; without
//! the cache the run is dominated by decoding the same three hundred-megabyte
//! files three hundred times each.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use astro_core::calibrate::{self, CalibrationParams, CalibrationReport, MasterRefs};
use astro_core::fits::{self, OutCard, SampleFormat};
use astro_core::model::{BayerPattern, CalibRole};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use tokio_util::sync::CancellationToken;

use crate::db::Db;
use crate::{ingest, library, AppState};

/// Bumped when the calibration arithmetic changes.
pub const CALIBRATOR_VERSION: i64 = 1;

// ── The request ──────────────────────────────────────────────────────────────

/// What the calibrate form sends.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CalibrateRequest {
    #[serde(default)]
    pub scope: CalibrateScope,
    #[serde(default)]
    pub params: CalibrationParams,
    /// Which roles to apply. Dark and flat by default; dropping flat is what you
    /// want when the flats have not been shot yet, and it is a legitimate thing
    /// to do rather than an error.
    #[serde(default = "default_roles")]
    pub roles: Vec<String>,
    /// Calibrate a light even when a requested role has no master, instead of
    /// skipping it.
    #[serde(default)]
    pub allow_missing: bool,
    /// Recalibrate lights that already have a live output.
    #[serde(default)]
    pub force: bool,
}

fn default_roles() -> Vec<String> {
    vec!["dark".into(), "flat".into()]
}

impl Default for CalibrateRequest {
    fn default() -> Self {
        CalibrateRequest {
            scope: CalibrateScope::default(),
            params: CalibrationParams::default(),
            roles: default_roles(),
            allow_missing: false,
            force: false,
        }
    }
}

impl CalibrateRequest {
    fn wanted_roles(&self) -> Vec<CalibRole> {
        self.roles
            .iter()
            .filter_map(|r| r.parse::<CalibRole>().ok())
            .collect()
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CalibrateScope {
    Frames {
        frame_ids: Vec<i64>,
    },
    Session {
        session_id: i64,
    },
    Target {
        target_id: i64,
        #[serde(default)]
        filter_id: Option<i64>,
        #[serde(default)]
        panel_id: Option<i64>,
    },
    All,
}

impl Default for CalibrateScope {
    fn default() -> Self {
        CalibrateScope::Frames {
            frame_ids: Vec::new(),
        }
    }
}

/// What a request would do, for the form.
#[derive(Debug, Clone, Serialize)]
pub struct CalibratePlan {
    pub total_lights: i64,
    pub ready: i64,
    /// Lights whose assignment for a requested role is still a raw group.
    pub missing_masters: i64,
    pub already_calibrated: i64,
    /// Estimated output size. 16-bit input written as 32-bit float doubles it,
    /// and running out of disk halfway through a 300-frame session is a bad way
    /// to find that out.
    pub estimated_output_bytes: i64,
    pub warnings: Vec<String>,
}

#[derive(Debug)]
pub enum CalibrateOutcome {
    Written { calibrated_id: i64 },
    AlreadyDone,
    Skipped(String),
}

// ── Selection ────────────────────────────────────────────────────────────────

/// One light and everything needed to calibrate it.
#[derive(Debug, Clone)]
struct LightRow {
    id: i64,
    path: String,
    width_px: i64,
    height_px: i64,
    exposure_s: f64,
    date_obs_utc: String,
    bayer_pattern: Option<String>,
    row_order: Option<String>,
    roi_x: Option<i64>,
    roi_y: Option<i64>,
    gain: Option<i64>,
    bin_x: i64,
    bin_y: i64,
    calib_sig: String,
    target: Option<String>,
    panel_index: Option<i64>,
    session_id: Option<i64>,
    session_site: Option<String>,
    night_of: Option<String>,
    train: Option<String>,
    filter: Option<String>,
    already_calibrated: bool,
}

async fn load_lights(db: &Db, req: &CalibrateRequest) -> Result<Vec<LightRow>> {
    let mut sql = String::from(
        "SELECT f.id, f.path, f.width_px, f.height_px, f.exposure_s,
                f.date_obs_utc, f.bayer_pattern, f.row_order, f.roi_x, f.roi_y,
                f.gain, f.bin_x, f.bin_y, f.calib_sig,
                t.name AS target, p.panel_index, s.night_of,
                f.session_id, si.name AS session_site,
                ot.name AS train, fi.name AS filter,
                EXISTS (SELECT 1 FROM calibrated_frames cf
                         WHERE cf.source_frame_id = f.id AND cf.is_superseded = 0)
                  AS already_calibrated
         FROM frames f
         LEFT JOIN targets        t  ON t.id  = f.target_id
         LEFT JOIN mosaic_panels  p  ON p.id  = f.panel_id
         LEFT JOIN sessions       s  ON s.id  = f.session_id
         LEFT JOIN sites          si ON si.id = s.site_id
         LEFT JOIN optical_trains ot ON ot.id = f.optical_train_id
         LEFT JOIN filters        fi ON fi.id = f.filter_id
         WHERE f.frame_type = 'light' AND f.deleted_at IS NULL
           AND f.materialized = 1 AND f.is_rejected = 0",
    );
    let mut binds: Vec<i64> = Vec::new();

    match &req.scope {
        CalibrateScope::Frames { frame_ids } => {
            if frame_ids.is_empty() {
                return Ok(Vec::new());
            }
            sql.push_str(" AND f.id IN (");
            sql.push_str(&vec!["?"; frame_ids.len()].join(","));
            sql.push(')');
            binds.extend(frame_ids);
        }
        CalibrateScope::Session { session_id } => {
            sql.push_str(" AND f.session_id = ?");
            binds.push(*session_id);
        }
        CalibrateScope::Target {
            target_id,
            filter_id,
            panel_id,
        } => {
            sql.push_str(" AND f.target_id = ?");
            binds.push(*target_id);
            if let Some(id) = filter_id {
                sql.push_str(" AND f.filter_id = ?");
                binds.push(*id);
            }
            if let Some(id) = panel_id {
                sql.push_str(" AND f.panel_id = ?");
                binds.push(*id);
            }
        }
        CalibrateScope::All => {}
    }

    // Grouped by signature so consecutive lights share masters, which is what
    // makes the master cache worth having. Within a signature, by session and
    // filter for the same reason, then by id for determinism.
    sql.push_str(" ORDER BY f.calib_sig, f.session_id, f.filter_id, f.id");

    let mut query = sqlx::query(&sql);
    for b in &binds {
        query = query.bind(b);
    }

    Ok(query
        .fetch_all(&db.read)
        .await?
        .iter()
        .map(|r| LightRow {
            id: r.get("id"),
            path: r.get("path"),
            width_px: r.get("width_px"),
            height_px: r.get("height_px"),
            exposure_s: r.get("exposure_s"),
            date_obs_utc: r.get("date_obs_utc"),
            bayer_pattern: r.get("bayer_pattern"),
            row_order: r.get("row_order"),
            roi_x: r.get("roi_x"),
            roi_y: r.get("roi_y"),
            gain: r.get("gain"),
            bin_x: r.get("bin_x"),
            bin_y: r.get("bin_y"),
            calib_sig: r.get("calib_sig"),
            target: r.get("target"),
            panel_index: r.get("panel_index"),
            session_id: r.get("session_id"),
            session_site: r.get("session_site"),
            night_of: r.get("night_of"),
            train: r.get("train"),
            filter: r.get("filter"),
            already_calibrated: r.get::<i64, _>("already_calibrated") == 1,
        })
        .collect())
}

/// A master this light is assigned, resolved to a file.
#[derive(Debug, Clone)]
struct AssignedMaster {
    role: CalibRole,
    master_id: i64,
    path: String,
    exposure_s: Option<f64>,
    is_bias_subtracted: bool,
    bayer_pattern: Option<String>,
    row_order: Option<String>,
    width_px: i64,
    height_px: i64,
}

/// The masters assigned to one light, plus the roles that resolved only to a raw
/// group.
async fn assignments_for(
    db: &Db,
    frame_id: i64,
    roles: &[CalibRole],
) -> Result<(Vec<AssignedMaster>, Vec<String>)> {
    let mut found = Vec::new();
    let mut unmet = Vec::new();

    for role in roles {
        let row = sqlx::query(
            "SELECT a.master_id, a.group_id,
                    m.path, m.exposure_s, m.is_bias_subtracted, m.bayer_pattern,
                    m.row_order, m.width_px, m.height_px, m.is_retired
             FROM calibration_assignments a
             LEFT JOIN calibration_masters m ON m.id = a.master_id
             WHERE a.light_frame_id = ? AND a.role = ?",
        )
        .bind(frame_id)
        .bind(role.as_str())
        .fetch_optional(&db.read)
        .await?;

        match row {
            None => unmet.push(format!("no {} is assigned", role.as_str())),
            Some(r) => match r.get::<Option<i64>, _>("master_id") {
                Some(master_id) if r.get::<i64, _>("is_retired") == 0 => {
                    found.push(AssignedMaster {
                        role: *role,
                        master_id,
                        path: r.get("path"),
                        exposure_s: r.get("exposure_s"),
                        is_bias_subtracted: r.get::<i64, _>("is_bias_subtracted") == 1,
                        bayer_pattern: r.get("bayer_pattern"),
                        row_order: r.get("row_order"),
                        width_px: r.get("width_px"),
                        height_px: r.get("height_px"),
                    });
                }
                Some(_) => unmet.push(format!(
                    "the assigned {} master has been retired",
                    role.as_str()
                )),
                None => unmet.push(format!(
                    "the best {} is still raw group #{} — stack it into a master first",
                    role.as_str(),
                    r.get::<Option<i64>, _>("group_id").unwrap_or(0)
                )),
            },
        }
    }
    Ok((found, unmet))
}

// ── Preview ──────────────────────────────────────────────────────────────────

pub async fn preview(db: &Db, req: &CalibrateRequest) -> Result<CalibratePlan> {
    let lights = load_lights(db, req).await?;
    let roles = req.wanted_roles();
    let mut plan = CalibratePlan {
        total_lights: lights.len() as i64,
        ready: 0,
        missing_masters: 0,
        already_calibrated: 0,
        estimated_output_bytes: 0,
        warnings: Vec::new(),
    };
    if req.roles.len() != roles.len() {
        plan.warnings
            .push("some requested roles were not recognised and will be ignored".into());
    }

    for light in &lights {
        if light.already_calibrated && !req.force {
            plan.already_calibrated += 1;
            continue;
        }
        let (found, _) = assignments_for(db, light.id, &roles).await?;
        if found.len() < roles.len() && !req.allow_missing {
            plan.missing_masters += 1;
            continue;
        }
        plan.ready += 1;
        // A rough figure is the useful one: header overhead is negligible next
        // to the pixel array.
        plan.estimated_output_bytes +=
            light.width_px * light.height_px * req.params.output.bytes() as i64;
    }

    if plan.missing_masters > 0 {
        plan.warnings.push(format!(
            "{} light{} will be skipped because a master they need has not been built yet",
            plan.missing_masters,
            if plan.missing_masters == 1 { "" } else { "s" }
        ));
    }
    if req.params.output == SampleFormat::F32 {
        plan.warnings.push(
            "32-bit float output is roughly twice the size of a 16-bit original — check \
             there is room before starting"
                .into(),
        );
    }
    Ok(plan)
}

// ── The job ──────────────────────────────────────────────────────────────────

pub async fn start(state: AppState, req: CalibrateRequest) -> Result<i64> {
    let params_json = serde_json::to_string(&req)?;
    let row = sqlx::query(
        "INSERT INTO ingest_jobs (kind, state, params_json)
         VALUES ('calibrate', 'queued', ?) RETURNING id",
    )
    .bind(&params_json)
    .fetch_one(&state.db.write)
    .await?;
    let job_id: i64 = row.get(0);
    let token = state.ingest.register(job_id);

    tokio::spawn(async move {
        if let Err(e) = run(state.clone(), job_id, req, token).await {
            tracing::error!(job_id, error = %e, "calibrate job failed");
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
    req: CalibrateRequest,
    cancel: CancellationToken,
) -> Result<()> {
    let lights = load_lights(&state.db, &req).await?;
    sqlx::query(
        "UPDATE ingest_jobs SET state = 'running', total = ?,
            started_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?",
    )
    .bind(lights.len() as i64)
    .bind(job_id)
    .execute(&state.db.write)
    .await?;
    publish(&state, job_id).await;

    let mut cache = MasterCache::default();
    for light in &lights {
        if cancel.is_cancelled() {
            finish(&state, job_id, "cancelled", None).await?;
            return Ok(());
        }
        set_current(&state, job_id, &light.path).await;

        let outcome = match calibrate_one(&state, Some(job_id), light, &req, &mut cache).await {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!(job_id, frame = light.id, error = %e, "calibrating a light failed");
                record(&state, job_id, "failed", Some(e.to_string())).await?;
                publish(&state, job_id).await;
                continue;
            }
        };
        match outcome {
            CalibrateOutcome::Written { calibrated_id } => {
                tracing::debug!(job_id, frame = light.id, calibrated_id, "light calibrated");
                record(&state, job_id, "imported", None).await?
            }
            CalibrateOutcome::AlreadyDone => {
                record(&state, job_id, "duplicates", None).await?
            }
            CalibrateOutcome::Skipped(reason) => {
                tracing::info!(job_id, frame = light.id, %reason, "light skipped");
                record(&state, job_id, "skipped", Some(reason)).await?
            }
        }
        publish(&state, job_id).await;
    }

    finish(&state, job_id, "done", None).await?;
    Ok(())
}

/// Calibrate one light.
async fn calibrate_one(
    state: &AppState,
    job_id: Option<i64>,
    light: &LightRow,
    req: &CalibrateRequest,
    cache: &mut MasterCache,
) -> Result<CalibrateOutcome> {
    if light.already_calibrated && !req.force {
        return Ok(CalibrateOutcome::AlreadyDone);
    }
    let roles = req.wanted_roles();
    let (assigned, unmet) = assignments_for(&state.db, light.id, &roles).await?;
    if !unmet.is_empty() && !req.allow_missing {
        return Ok(CalibrateOutcome::Skipped(unmet.join("; ")));
    }
    if assigned.is_empty() {
        return Ok(CalibrateOutcome::Skipped(
            "no masters to apply".into(),
        ));
    }

    // A cropped readout would need every master indexed at an offset, which the
    // calibration engine does not do. Skipping by name beats calibrating with a
    // silent misalignment of a few hundred pixels.
    for m in &assigned {
        if m.width_px != light.width_px || m.height_px != light.height_px {
            return Ok(CalibrateOutcome::Skipped(format!(
                "the {} master is {}x{} but this light is {}x{} (cropped readout); \
                 crop-aware calibration is not implemented",
                m.role.as_str(),
                m.width_px,
                m.height_px,
                light.width_px,
                light.height_px
            )));
        }
        if m.bayer_pattern != light.bayer_pattern {
            return Ok(CalibrateOutcome::Skipped(format!(
                "the {} master has BAYERPAT {:?} but this light has {:?}; calibrating \
                 across them would subtract one colour from another",
                m.role.as_str(),
                m.bayer_pattern,
                light.bayer_pattern
            )));
        }
        if m.row_order != light.row_order {
            return Ok(CalibrateOutcome::Skipped(format!(
                "the {} master has ROWORDER {:?} but this light has {:?}; one of them \
                 is upside down relative to the other",
                m.role.as_str(),
                m.row_order,
                light.row_order
            )));
        }
    }
    let _ = (job_id, light.roi_x, light.roi_y);

    // Load whatever is not already cached, before taking the CPU permit: this is
    // IO, and holding a compute permit through it would idle a core.
    let cfa = light
        .bayer_pattern
        .as_deref()
        .and_then(|p| p.parse::<BayerPattern>().ok());
    for m in &assigned {
        cache
            .ensure(state, m, &req.params, light.width_px as usize, light.height_px as usize, cfa)
            .await?;
    }

    let dark = assigned.iter().find(|m| m.role == CalibRole::Dark);
    let bias = assigned.iter().find(|m| m.role == CalibRole::Bias);
    let flat = assigned.iter().find(|m| m.role == CalibRole::Flat);

    let permit = state.ingest.cpu_permit().await;
    let root = state.config.library_root.clone();
    let relative_in = light.path.clone();
    let params = req.params;
    let (w, h) = (light.width_px as usize, light.height_px as usize);
    let exposure = light.exposure_s;
    let dark_pixels = dark.map(|m| cache.get(m.master_id));
    let bias_pixels = bias.map(|m| cache.get(m.master_id));
    let flat_pixels = flat.map(|m| cache.get(m.master_id));
    let flat_norm = flat.map(|m| cache.norm_value(m.master_id));
    let dark_is_bias_subtracted = dark.map(|m| m.is_bias_subtracted).unwrap_or(false);
    let dark_exposure = dark.and_then(|m| m.exposure_s);
    let applied: Vec<CalibRole> = assigned.iter().map(|m| m.role).collect();

    let built = tokio::task::spawn_blocking(move || -> Result<BuiltFrame> {
        let (image, header) = crate::frameset::load_frame(&root, &relative_in)?;
        if image.spec.width != w || image.spec.height != h {
            anyhow::bail!(
                "the file is {}x{} but the database says {w}x{h}",
                image.spec.width,
                image.spec.height
            );
        }
        let mut pixels = image.data;
        let masters = MasterRefs {
            bias: bias_pixels.as_ref().map(|p| p.as_slice()),
            dark: dark_pixels.as_ref().map(|p| p.as_slice()),
            dark_is_bias_subtracted,
            dark_exposure_s: dark_exposure,
            flat: flat_pixels.as_ref().map(|p| p.as_slice()),
        };
        let report = calibrate::calibrate(&mut pixels, w, h, &masters, &params, cfa, exposure)?;

        let cards = calibrated_cards(&header, &params, &report, &applied, flat_norm);
        let (bytes, clamped) = fits::write_image(w, h, &pixels, params.output, &cards)?;
        Ok(BuiltFrame {
            content_hash: blake3::hash(&bytes).to_hex().to_string(),
            bytes,
            clamped,
            report,
        })
    })
    .await??;
    drop(permit);

    if built.clamped > 0 {
        tracing::warn!(
            frame = light.id,
            clamped = built.clamped,
            "calibrated output clipped samples at 16 bits"
        );
    }

    // ── The file, then the row ──────────────────────────────────────────────
    let parts = library::PathParts {
        frame_type: astro_core::model::FrameType::Light,
        target: light.target.clone(),
        panel_index: light.panel_index,
        session_id: light.session_id,
        session_site: light.session_site.clone(),
        night_of: light.night_of.clone(),
        train: light.train.clone(),
        filter: light.filter.clone(),
        camera: String::new(), // unused by the light branch
        bin_x: light.bin_x,
        bin_y: light.bin_y,
        gain: light.gain,
        offset_adu: None,
        readout_mode: None,
        exposure_s: light.exposure_s,
        set_temp_c: None,
        date_obs_utc: light.date_obs_utc.clone(),
        content_hash: light.calib_sig.clone(),
    };
    let relative = library::calibrated_path(&parts, &built.content_hash);
    library::write_atomic(&state.config.library_root, &relative, &built.bytes)?;
    let relative = relative.to_string_lossy().to_string();

    // Supersede rather than replace: something may already hold the old row's
    // id, and the partial unique index only constrains live rows.
    sqlx::query(
        "UPDATE calibrated_frames SET is_superseded = 1
         WHERE source_frame_id = ? AND is_superseded = 0",
    )
    .bind(light.id)
    .execute(&state.db.write)
    .await?;

    let params_json = serde_json::to_string(&req.params)?;
    let row = sqlx::query(
        "INSERT INTO calibrated_frames
            (source_frame_id, path, content_hash, file_size, width_px, height_px,
             bitpix, bayer_pattern, row_order, pedestal_adu, dark_scale,
             flat_norm_value, background_median, cosmetic_fixed, params_json,
             job_id, calibrator_version)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         RETURNING id",
    )
    .bind(light.id)
    .bind(&relative)
    .bind(&built.content_hash)
    .bind(built.bytes.len() as i64)
    .bind(light.width_px)
    .bind(light.height_px)
    .bind(req.params.output.bitpix().code())
    .bind(&light.bayer_pattern)
    .bind(&light.row_order)
    .bind(req.params.pedestal as f64)
    .bind(built.report.dark_scale.map(|k| k as f64))
    .bind(flat_norm.map(|v| v as f64))
    .bind(built.report.background_median as f64)
    .bind(built.report.cosmetic_pixels_fixed as i64)
    .bind(&params_json)
    .bind(job_id)
    .bind(CALIBRATOR_VERSION)
    .fetch_one(&state.db.write)
    .await?;
    let calibrated_id: i64 = row.get(0);

    for m in &assigned {
        sqlx::query(
            "INSERT INTO calibrated_frame_masters (calibrated_id, role, master_id)
             VALUES (?, ?, ?)",
        )
        .bind(calibrated_id)
        .bind(m.role.as_str())
        .bind(m.master_id)
        .execute(&state.db.write)
        .await?;
    }

    Ok(CalibrateOutcome::Written { calibrated_id })
}

struct BuiltFrame {
    bytes: Vec<u8>,
    content_hash: String,
    clamped: u64,
    report: CalibrationReport,
}

/// The cards a calibrated light carries.
///
/// Both card sets, unlike a master: this is the same exposure of the same sky,
/// so its pointing, its WCS and its target are all still true, and dropping the
/// WCS would throw away a plate solve.
fn calibrated_cards(
    source: &fits::Header,
    params: &CalibrationParams,
    report: &CalibrationReport,
    applied: &[CalibRole],
    flat_norm: Option<f32>,
) -> Vec<OutCard> {
    let mut keywords: Vec<&str> = fits::CARRY_ALWAYS.to_vec();
    keywords.extend_from_slice(fits::CARRY_LIGHT_ONLY);
    let mut cards = fits::carry_cards(source, &keywords);

    cards.push(OutCard::str("IMAGETYP", "Light Frame"));
    if params.pedestal != 0.0 {
        cards.push(
            OutCard::int("PEDESTAL", params.pedestal.round() as i64)
                .with_comment("ADU added after calibration"),
        );
    }
    // The Siril/PixInsight convention: one letter per stage applied.
    let calstat: String = applied
        .iter()
        .map(|r| match r {
            CalibRole::Bias => "B",
            CalibRole::Dark => "D",
            CalibRole::Flat => "F",
            CalibRole::DarkFlat => "d",
        })
        .collect();
    if !calstat.is_empty() {
        cards.push(OutCard::str("CALSTAT", calstat).with_comment("bias/dark/flat applied"));
    }

    let mut history = format!("astro-manager calibrate v{CALIBRATOR_VERSION}:");
    if let Some(k) = report.dark_scale {
        history.push_str(&format!(" dark k={k:.4}"));
    }
    if let Some(n) = flat_norm {
        history.push_str(&format!(" flat norm={n:.2}"));
    }
    history.push_str(&format!(
        " pedestal={} cosmetic={} floored={}",
        params.pedestal, report.cosmetic_pixels_fixed, report.flat_floor_pixels
    ));
    cards.extend(fits::history_cards(&history));

    cards
}

// ── The master cache ─────────────────────────────────────────────────────────

/// Decoded masters, keyed by id.
///
/// Bounded by count rather than bytes because the count is small and known: a
/// light needs at most a bias, a dark and a flat, so holding four entries always
/// covers the working set of one signature and never grows without limit.
#[derive(Default)]
struct MasterCache {
    pixels: HashMap<i64, Arc<Vec<f32>>>,
    /// The level each flat was normalized by, before normalization.
    norms: HashMap<i64, f32>,
    /// Insertion order, for eviction.
    order: Vec<i64>,
}

/// Four is a bias, a dark, a flat and one spare across a signature boundary.
const CACHE_CAPACITY: usize = 4;

impl MasterCache {
    async fn ensure(
        &mut self,
        state: &AppState,
        master: &AssignedMaster,
        params: &CalibrationParams,
        width: usize,
        height: usize,
        cfa: Option<BayerPattern>,
    ) -> Result<()> {
        if self.pixels.contains_key(&master.master_id) {
            return Ok(());
        }

        let root = state.config.library_root.clone();
        let path = master.path.clone();
        let role = master.role;
        let norm = params.flat_normalization;
        let min_divisor = params.flat_min_divisor;

        let (pixels, level) = tokio::task::spawn_blocking(move || -> Result<(Vec<f32>, f32)> {
            let (image, _) = crate::frameset::load_frame(&root, &path)
                .with_context(|| format!("loading the {} master", role.as_str()))?;
            let mut data = image.data;
            // A flat is normalized once here rather than once per light: it is
            // the same divisor every time, and it is what the light is divided
            // by rather than the raw ADU.
            let level = match role {
                CalibRole::Flat | CalibRole::DarkFlat => {
                    let (level, floored) =
                        calibrate::normalize_flat(&mut data, width, height, norm, min_divisor, cfa);
                    if floored > 0 {
                        tracing::info!(
                            floored,
                            "flat pixels hit the divisor floor; heavy vignetting or a mask"
                        );
                    }
                    level
                }
                _ => 1.0,
            };
            Ok((data, level))
        })
        .await??;

        if pixels.len() != width * height {
            anyhow::bail!(
                "the {} master is {} samples but this light is {}x{}",
                role.as_str(),
                pixels.len(),
                width,
                height
            );
        }

        while self.order.len() >= CACHE_CAPACITY {
            let evicted = self.order.remove(0);
            self.pixels.remove(&evicted);
            self.norms.remove(&evicted);
        }
        self.pixels.insert(master.master_id, Arc::new(pixels));
        self.norms.insert(master.master_id, level);
        self.order.push(master.master_id);
        Ok(())
    }

    fn get(&self, master_id: i64) -> Arc<Vec<f32>> {
        Arc::clone(&self.pixels[&master_id])
    }

    fn norm_value(&self, master_id: i64) -> f32 {
        self.norms.get(&master_id).copied().unwrap_or(1.0)
    }
}

// ── Job bookkeeping ──────────────────────────────────────────────────────────

async fn set_current(state: &AppState, job_id: i64, path: &str) {
    if let Ok(mut p) = ingest::job_progress(state, job_id).await {
        p.current_path = Some(path.to_string());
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

async fn finish(state: &AppState, job_id: i64, job_state: &str, note: Option<String>) -> Result<()> {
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
