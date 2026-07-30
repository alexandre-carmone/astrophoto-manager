//! Running the calibration matcher against the database.
//!
//! The rules themselves live in `astro_core::calibration`; this module's job is
//! to feed them candidates and persist the result.
//!
//! # Why classes rather than per-frame queries
//!
//! Matching each light individually would issue three queries per light — 15 000
//! for a 5000-frame library. But the answer depends only on
//! `(calib_sig, exposure, temperature, train, filter, session)`, and a night's
//! worth of subs on one target collapses into a single such class. So we group
//! first, run one candidate query per class per role, score in Rust, and fan the
//! verdict out to every light in the class in one statement.

use anyhow::Result;
use astro_core::calibration::{
    CalibClass, CalibSignature, Candidate, CandidateKind, Eligibility, MATCHER_VERSION, Roi,
    ScoredCandidate, TrainEvent, rank,
};
use astro_core::model::CalibRole;
use serde::Serialize;
use sqlx::{Row, SqlitePool};

use crate::db::Db;

/// Summary of a match run, returned to the UI.
#[derive(Debug, Default, Serialize)]
pub struct MatchReport {
    pub lights_considered: i64,
    pub classes: usize,
    pub assignments_written: i64,
    pub unmatched: Vec<Unmatched>,
}

/// A class that found nothing for a role, together with the nearest miss.
///
/// Reporting the closest rejected candidate and *why* it was rejected is the
/// point: "nearest dark is 300s, yours is 180s" tells the user what to shoot,
/// whereas an empty result tells them nothing.
#[derive(Debug, Serialize)]
pub struct Unmatched {
    pub role: String,
    pub frame_count: i64,
    pub description: String,
    pub nearest_miss: Option<String>,
}

/// Convert an ISO-8601 timestamp to decimal days, so age arithmetic is a
/// subtraction. The epoch is arbitrary — only differences are used.
fn to_days(iso: &str) -> f64 {
    match iso.parse::<chrono::DateTime<chrono::Utc>>() {
        Ok(dt) => dt.timestamp() as f64 / 86400.0,
        Err(_) => 0.0,
    }
}

/// One group of lights that share a calibration answer.
struct ClassRow {
    class: CalibClass,
    frame_ids: Vec<i64>,
    description: String,
}

/// Which lights a manual assignment applies to.
///
/// Either an explicit list, or the coverage class the user was looking at —
/// picking a flat set for one frame at a time would be unusable across 300 subs.
#[derive(Debug, Default, serde::Deserialize)]
pub struct LightSelector {
    pub light_frame_ids: Option<Vec<i64>>,
    pub target_id: Option<i64>,
    pub filter_id: Option<i64>,
    pub optical_train_id: Option<i64>,
    pub panel_id: Option<i64>,
    pub exposure_s: Option<f64>,
}

impl LightSelector {
    /// Resolve to concrete frame ids.
    ///
    /// Deliberately refuses to match everything when no criteria are given: an
    /// empty selector pinning one flat set across the whole library would be a
    /// very unpleasant surprise.
    pub async fn resolve(&self, pool: &SqlitePool) -> Result<Vec<i64>> {
        if let Some(ids) = &self.light_frame_ids {
            return Ok(ids.clone());
        }
        if self.target_id.is_none()
            && self.filter_id.is_none()
            && self.optical_train_id.is_none()
            && self.panel_id.is_none()
        {
            anyhow::bail!("refusing to apply to every light; narrow it by target, filter or train");
        }

        let rows = sqlx::query(
            "SELECT id FROM frames
             WHERE frame_type = 'light' AND deleted_at IS NULL
               AND (?1 IS NULL OR target_id = ?1)
               AND (?2 IS NULL OR filter_id = ?2)
               AND (?3 IS NULL OR optical_train_id = ?3)
               AND (?4 IS NULL OR panel_id = ?4)
               AND (?5 IS NULL OR ABS(exposure_s - ?5) < 0.01)",
        )
        .bind(self.target_id)
        .bind(self.filter_id)
        .bind(self.optical_train_id)
        .bind(self.panel_id)
        .bind(self.exposure_s)
        .fetch_all(pool)
        .await?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    }
}

/// Pin a chosen calibration set to a group of lights.
///
/// The choice is recorded as manual *and* pinned, so a later re-match — which
/// happens automatically whenever calibration frames are imported or a train
/// event is recorded — leaves it alone.
pub async fn assign_manual(
    db: &Db,
    role: CalibRole,
    master_id: Option<i64>,
    group_id: Option<i64>,
    light_frame_ids: &[i64],
) -> Result<i64> {
    if master_id.is_some() == group_id.is_some() {
        anyhow::bail!("specify exactly one of master_id or group_id");
    }

    // Session locality is not overridable by hand. Every other rejection is — the
    // age limit, the flat level, a rotation the user knows was harmless — because
    // those are heuristics about *quality* and the user may know better. Ownership
    // is not a heuristic: a pin across sessions would put another night's frames
    // into this night's calibration through the one door the copy was built to
    // replace, and it would do it invisibly, because a pinned assignment is
    // exactly what the matcher stops re-examining.
    let foreign: Option<i64> = sqlx::query_scalar(
        "SELECT f.id
           FROM frames f
          WHERE f.id IN (SELECT value FROM json_each(?))
            AND f.session_id IS NOT (
                CASE WHEN ?2 IS NOT NULL
                     THEN (SELECT session_id FROM calibration_masters  WHERE id = ?2)
                     ELSE (SELECT session_id FROM calibration_groups   WHERE id = ?3)
                END)
          LIMIT 1",
    )
    .bind(serde_json::to_string(light_frame_ids)?)
    .bind(master_id)
    .bind(group_id)
    .fetch_optional(&db.read)
    .await?;
    if foreign.is_some() {
        anyhow::bail!(
            "that belongs to another session. Copy the master into this session and pin the \
             copy — calibration is session-owned, so a pin cannot borrow another night's \
             frames"
        );
    }

    let mut tx = db.write.begin().await?;
    let mut written = 0;
    for &frame_id in light_frame_ids {
        let result = sqlx::query(
            "INSERT INTO calibration_assignments
                (light_frame_id, role, master_id, group_id, score, reasons_json,
                 is_manual, is_pinned, matcher_version)
             VALUES (?, ?, ?, ?, 0,
                     '[{\"name\":\"manual\",\"penalty\":0.0,\"detail\":\"chosen by hand\"}]',
                     1, 1, ?)
             ON CONFLICT(light_frame_id, role) DO UPDATE SET
                master_id = excluded.master_id, group_id = excluded.group_id,
                score = 0, reasons_json = excluded.reasons_json,
                is_manual = 1, is_pinned = 1,
                matched_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')",
        )
        .bind(frame_id)
        .bind(role.as_str())
        .bind(master_id)
        .bind(group_id)
        .bind(MATCHER_VERSION)
        .execute(&mut *tx)
        .await?;
        written += result.rows_affected() as i64;
    }
    tx.commit().await?;
    Ok(written)
}

/// Drop a manual pin so automatic matching takes over again.
pub async fn unpin(db: &Db, role: CalibRole, light_frame_ids: &[i64]) -> Result<i64> {
    let mut tx = db.write.begin().await?;
    let mut cleared = 0;
    for &frame_id in light_frame_ids {
        let result = sqlx::query(
            "DELETE FROM calibration_assignments
             WHERE light_frame_id = ? AND role = ? AND is_pinned = 1",
        )
        .bind(frame_id)
        .bind(role.as_str())
        .execute(&mut *tx)
        .await?;
        cleared += result.rows_affected() as i64;
    }
    tx.commit().await?;
    Ok(cleared)
}

/// Every candidate for a role, scored, including the rejected ones.
///
/// The rejected entries are the point: choosing by hand usually means the
/// automatic answer was "nothing", and the user needs to see what was available
/// and why each was turned down before overruling it.
#[derive(Debug, Serialize)]
pub struct CandidateView {
    pub kind: String,
    pub id: i64,
    pub eligible: bool,
    pub score: Option<f64>,
    pub reason: Option<String>,
    pub frame_count: i64,
    pub exposure_s: Option<f64>,
    pub set_temp_c: Option<f64>,
    pub panel_id: Option<i64>,
    pub session_id: Option<i64>,
    pub obs_day: f64,
    /// Whether a master may be scaled to another exposure. The picker shows it
    /// because it is the difference between a dark that can serve a 180 s light
    /// and one that cannot, and nothing else on the row reveals it.
    pub is_scalable: bool,
}

/// List the candidates for the class a light belongs to.
pub async fn candidates_for_light(
    db: &Db,
    light_frame_id: i64,
    role: CalibRole,
) -> Result<Vec<CandidateView>> {
    let cfg = db.match_config().await;
    let class = class_for_light(db, light_frame_id).await?;
    let cands = load_candidates(&db.read, &class, role).await?;
    let events = match class.optical_train_id {
        Some(id) if role == CalibRole::Flat => load_train_events(&db.read, id).await?,
        _ => Vec::new(),
    };

    Ok(rank(&class, cands, role, &cfg, &events)
        .into_iter()
        .map(|s| CandidateView {
            kind: match s.candidate.kind {
                CandidateKind::Master => "master".into(),
                CandidateKind::Group => "group".into(),
            },
            id: s.candidate.id,
            eligible: s.eligibility.is_eligible(),
            score: s.eligibility.score(),
            reason: match &s.eligibility {
                Eligibility::Rejected { why, .. } => Some(why.clone()),
                Eligibility::Eligible { rules, .. } => rules
                    .iter()
                    .filter_map(|r| r.detail.clone())
                    .next()
                    .or_else(|| (!rules.is_empty()).then(|| "usable".into())),
            },
            frame_count: s.candidate.frame_count,
            exposure_s: s.candidate.exposure_s,
            set_temp_c: s.candidate.set_temp_c,
            panel_id: s.candidate.panel_id,
            session_id: s.candidate.session_id,
            is_scalable: s.candidate.is_scalable,
            obs_day: s.candidate.obs_day,
        })
        .collect())
}

/// Build the calibration class a single light belongs to.
async fn class_for_light(db: &Db, light_frame_id: i64) -> Result<CalibClass> {
    let r = sqlx::query(
        "SELECT f.camera_id, f.bin_x, f.bin_y, f.gain, f.offset_adu,
                f.width_px, f.height_px, f.readout_mode, f.roi_x, f.roi_y,
                f.exposure_s, f.set_temp_c, f.ccd_temp_c, f.temp_source,
                f.optical_train_id, f.filter_id, f.session_id, f.panel_id,
                f.date_obs_utc, f.rotation_deg,
                c.is_cooled, c.has_amp_glow, c.dark_max_age_days
         FROM frames f JOIN cameras c ON c.id = f.camera_id
         WHERE f.id = ? AND f.deleted_at IS NULL",
    )
    .bind(light_frame_id)
    .fetch_one(&db.read)
    .await?;

    let roi = match (
        r.get::<Option<i64>, _>("roi_x"),
        r.get::<Option<i64>, _>("roi_y"),
    ) {
        (Some(x), Some(y)) => Some(Roi {
            x: x as u32,
            y: y as u32,
        }),
        _ => None,
    };

    Ok(CalibClass {
        signature: CalibSignature {
            camera_id: r.get("camera_id"),
            bin_x: r.get::<i64, _>("bin_x") as u32,
            bin_y: r.get::<i64, _>("bin_y") as u32,
            gain: r.get("gain"),
            offset_adu: r.get("offset_adu"),
            width_px: r.get::<i64, _>("width_px") as u32,
            height_px: r.get::<i64, _>("height_px") as u32,
            readout_mode: r.get("readout_mode"),
        },
        roi,
        exposure_s: r.get("exposure_s"),
        set_temp_c: r.get("set_temp_c"),
        ccd_temp_c: r.get("ccd_temp_c"),
        temp_is_setpoint: r.get::<String, _>("temp_source") == "set",
        optical_train_id: r.get("optical_train_id"),
        filter_id: r.get("filter_id"),
        session_id: r.get("session_id"),
        panel_id: r.get("panel_id"),
        obs_day: to_days(&r.get::<String, _>("date_obs_utc")),
        rotation_deg: r.get("rotation_deg"),
        camera_is_cooled: r.get::<i64, _>("is_cooled") == 1,
        camera_has_amp_glow: r.get::<i64, _>("has_amp_glow") == 1,
        camera_dark_max_age_days: r
            .get::<Option<i64>, _>("dark_max_age_days")
            .map(|v| v as f64),
    })
}

/// Re-match every light, or only those for one target.
pub async fn run(db: &Db, target_id: Option<i64>) -> Result<MatchReport> {
    let cfg = db.match_config().await;
    let classes = load_classes(db, target_id).await?;

    let mut report = MatchReport {
        classes: classes.len(),
        ..Default::default()
    };

    for cr in &classes {
        report.lights_considered += cr.frame_ids.len() as i64;

        for role in [CalibRole::Bias, CalibRole::Dark, CalibRole::Flat] {
            let candidates = load_candidates(&db.read, &cr.class, role).await?;
            let events = match cr.class.optical_train_id {
                Some(id) if role == CalibRole::Flat => load_train_events(&db.read, id).await?,
                _ => Vec::new(),
            };

            let ranked = rank(&cr.class, candidates, role, &cfg, &events);
            let best = ranked.iter().find(|s| s.eligibility.is_eligible());

            match best {
                Some(winner) => {
                    report.assignments_written += persist(db, &cr.frame_ids, role, winner).await?;
                }
                None => {
                    report.unmatched.push(Unmatched {
                        role: role.to_string(),
                        frame_count: cr.frame_ids.len() as i64,
                        description: cr.description.clone(),
                        nearest_miss: ranked.first().map(describe_rejection),
                    });
                }
            }
        }
    }

    Ok(report)
}

fn describe_rejection(s: &ScoredCandidate) -> String {
    match &s.eligibility {
        Eligibility::Rejected { why, .. } => why.clone(),
        Eligibility::Eligible { .. } => String::new(),
    }
}

/// Group the lights into calibration classes.
///
/// `set_temp_c` is bucketed to 0.5 °C so a cooler oscillating around its
/// setpoint does not shatter one night into fifty classes; the matcher still
/// compares the real values.
async fn load_classes(db: &Db, target_id: Option<i64>) -> Result<Vec<ClassRow>> {
    let sql = "
        SELECT f.calib_sig, f.exposure_s,
               ROUND(COALESCE(f.set_temp_c, -999.0) * 2) / 2 AS temp_bucket,
               f.optical_train_id, f.filter_id, f.session_id, f.panel_id,
               f.camera_id, f.bin_x, f.bin_y, f.gain, f.offset_adu,
               f.width_px, f.height_px, f.readout_mode,
               f.roi_x, f.roi_y, f.temp_source,
               AVG(f.ccd_temp_c)  AS ccd_temp,
               AVG(f.set_temp_c)  AS set_temp,
               MIN(f.date_obs_utc) AS first_obs,
               AVG(f.rotation_deg) AS rotation,
               c.is_cooled, c.has_amp_glow, c.dark_max_age_days,
               COALESCE(t.name, 'unsorted') AS target_name,
               COALESCE(fi.name, '-')       AS filter_name,
               GROUP_CONCAT(f.id)           AS frame_ids,
               COUNT(*)                     AS n
        FROM frames f
        JOIN cameras c ON c.id = f.camera_id
        LEFT JOIN targets t  ON t.id  = f.target_id
        LEFT JOIN filters fi ON fi.id = f.filter_id
        WHERE f.frame_type = 'light' AND f.is_rejected = 0 AND f.deleted_at IS NULL
          AND (?1 IS NULL OR f.target_id = ?1)
        GROUP BY f.calib_sig, f.exposure_s, temp_bucket,
                 f.optical_train_id, f.filter_id, f.session_id, f.panel_id";

    let rows = sqlx::query(sql).bind(target_id).fetch_all(&db.read).await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let frame_ids: Vec<i64> = r
            .get::<Option<String>, _>("frame_ids")
            .unwrap_or_default()
            .split(',')
            .filter_map(|s| s.trim().parse().ok())
            .collect();
        if frame_ids.is_empty() {
            continue;
        }

        let roi = match (
            r.get::<Option<i64>, _>("roi_x"),
            r.get::<Option<i64>, _>("roi_y"),
        ) {
            (Some(x), Some(y)) => Some(Roi {
                x: x as u32,
                y: y as u32,
            }),
            _ => None,
        };

        let first_obs: String = r.get("first_obs");
        let description = format!(
            "{} / {} / {:.0}s x{} on {}",
            r.get::<String, _>("target_name"),
            r.get::<String, _>("filter_name"),
            r.get::<f64, _>("exposure_s"),
            r.get::<i64, _>("n"),
            first_obs.split('T').next().unwrap_or("")
        );

        out.push(ClassRow {
            class: CalibClass {
                signature: CalibSignature {
                    camera_id: r.get("camera_id"),
                    bin_x: r.get::<i64, _>("bin_x") as u32,
                    bin_y: r.get::<i64, _>("bin_y") as u32,
                    gain: r.get("gain"),
                    offset_adu: r.get("offset_adu"),
                    width_px: r.get::<i64, _>("width_px") as u32,
                    height_px: r.get::<i64, _>("height_px") as u32,
                    readout_mode: r.get("readout_mode"),
                },
                roi,
                exposure_s: r.get("exposure_s"),
                set_temp_c: r.get("set_temp"),
                ccd_temp_c: r.get("ccd_temp"),
                temp_is_setpoint: r.get::<String, _>("temp_source") == "set",
                optical_train_id: r.get("optical_train_id"),
                filter_id: r.get("filter_id"),
                session_id: r.get("session_id"),
                panel_id: r.get("panel_id"),
                obs_day: to_days(&first_obs),
                rotation_deg: r.get("rotation"),
                camera_is_cooled: r.get::<i64, _>("is_cooled") == 1,
                camera_has_amp_glow: r.get::<i64, _>("has_amp_glow") == 1,
                camera_dark_max_age_days: r
                    .get::<Option<i64>, _>("dark_max_age_days")
                    .map(|v| v as f64),
            },
            frame_ids,
            description,
        });
    }
    Ok(out)
}

/// Fetch masters and raw groups that could plausibly serve this class.
///
/// SQL filters only on `calib_sig`, which is indexed; every judgement call —
/// tolerances, ages, scaling — happens in Rust where it is testable and can
/// explain itself. The one exception is the ROI case, where the signature
/// differs by design, so dimension-mismatched candidates are fetched too and
/// the matcher decides whether a crop is possible.
async fn load_candidates(
    pool: &SqlitePool,
    class: &CalibClass,
    role: CalibRole,
) -> Result<Vec<Candidate>> {
    let sig = class.signature.to_key();
    // Everything up to and including the gain/offset segment. When the light is
    // a subframe, matching on this prefix lets a full-frame master through for
    // the crop rule to consider.
    let prefix = sig
        .rsplit_once('|')
        .and_then(|(head, _)| head.rsplit_once('|').map(|(h, _)| h.to_string()))
        .unwrap_or_else(|| sig.clone());
    let use_prefix = class.roi.is_some();

    let type_name = role.as_str();

    let masters = sqlx::query(
        "SELECT id, calib_sig, camera_id, bin_x, bin_y, gain, offset_adu,
                width_px, height_px, readout_mode,
                exposure_s, set_temp_c, optical_train_id, filter_id, session_id, panel_id,
                COALESCE(obs_start_utc, created_at) AS obs,
                COALESCE(source_frame_count, 0) AS n,
                rotation_deg, is_scalable, mean_level_adu, valid_from, valid_until
         FROM calibration_masters
         WHERE master_type = ? AND is_retired = 0
           AND (calib_sig = ? OR (?3 = 1 AND calib_sig LIKE ? || '%'))",
    )
    .bind(type_name)
    .bind(&sig)
    .bind(use_prefix as i64)
    .bind(&prefix)
    .fetch_all(pool)
    .await?;

    let groups = sqlx::query(
        "SELECT g.id, g.calib_sig, g.camera_id, g.exposure_s, g.set_temp_c,
                g.optical_train_id, g.filter_id, g.session_id, g.panel_id,
                COALESCE(g.first_obs_utc, g.created_at) AS obs,
                g.frame_count, g.rotation_deg, g.mean_level_adu,
                (SELECT AVG(ccd_temp_c) FROM frames f
                  WHERE f.calibration_group_id = g.id AND f.deleted_at IS NULL) AS ccd_temp,
                c.full_well_adu
         FROM calibration_groups g
         JOIN cameras c ON c.id = g.camera_id
         WHERE g.group_type = ? AND g.is_retired = 0
           AND (g.calib_sig = ? OR (?3 = 1 AND g.calib_sig LIKE ? || '%'))",
    )
    .bind(type_name)
    .bind(&sig)
    .bind(use_prefix as i64)
    .bind(&prefix)
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(masters.len() + groups.len());

    for r in masters {
        let obs: String = r.get("obs");
        out.push(Candidate {
            id: r.get("id"),
            kind: CandidateKind::Master,
            signature: CalibSignature {
                camera_id: r.get("camera_id"),
                bin_x: r.get::<i64, _>("bin_x") as u32,
                bin_y: r.get::<i64, _>("bin_y") as u32,
                gain: r.get("gain"),
                offset_adu: r.get("offset_adu"),
                width_px: r.get::<i64, _>("width_px") as u32,
                height_px: r.get::<i64, _>("height_px") as u32,
                readout_mode: r.get("readout_mode"),
            },
            roi: None,
            exposure_s: r.get("exposure_s"),
            set_temp_c: r.get("set_temp_c"),
            ccd_temp_c: None,
            optical_train_id: r.get("optical_train_id"),
            filter_id: r.get("filter_id"),
            session_id: r.get("session_id"),
            panel_id: r.get("panel_id"),
            obs_day: to_days(&obs),
            frame_count: r.get("n"),
            rotation_deg: r.get("rotation_deg"),
            is_scalable: r.get::<i64, _>("is_scalable") == 1,
            mean_level_adu: r.get("mean_level_adu"),
            full_well_adu: None,
            valid_from_day: r
                .get::<Option<String>, _>("valid_from")
                .map(|s| to_days(&s)),
            valid_until_day: r
                .get::<Option<String>, _>("valid_until")
                .map(|s| to_days(&s)),
        });
    }

    for r in groups {
        let obs: String = r.get("obs");
        // A group's signature is stored as text; parse the geometry back out so
        // the matcher can compare dimensions for the ROI case.
        let calib_sig: String = r.get("calib_sig");
        let (width, height) = parse_dimensions(&calib_sig)
            .unwrap_or((class.signature.width_px, class.signature.height_px));

        out.push(Candidate {
            id: r.get("id"),
            kind: CandidateKind::Group,
            signature: CalibSignature {
                camera_id: r.get("camera_id"),
                width_px: width,
                height_px: height,
                ..parse_signature_settings(&calib_sig, &class.signature)
            },
            roi: None,
            exposure_s: r.get("exposure_s"),
            set_temp_c: r.get("set_temp_c"),
            ccd_temp_c: r.get("ccd_temp"),
            optical_train_id: r.get("optical_train_id"),
            filter_id: r.get("filter_id"),
            session_id: r.get("session_id"),
            panel_id: r.get("panel_id"),
            obs_day: to_days(&obs),
            frame_count: r.get("frame_count"),
            rotation_deg: r.get("rotation_deg"),
            // A raw set still contains the bias pedestal, so it can never be
            // scaled to a different exposure time.
            is_scalable: false,
            mean_level_adu: r.get("mean_level_adu"),
            full_well_adu: r.get("full_well_adu"),
            valid_from_day: None,
            valid_until_day: None,
        });
    }

    Ok(out)
}

/// Pull `WxH` back out of a `calib_sig` string.
fn parse_dimensions(sig: &str) -> Option<(u32, u32)> {
    let parts: Vec<&str> = sig.split('|').collect();
    let dims = parts.get(4)?;
    let (w, h) = dims.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// Recover binning, gain, offset and readout mode from a `calib_sig`.
///
/// Falls back to the light's own values on a malformed signature, which then
/// compares equal and lets the other rules do the rejecting rather than
/// producing a spurious "binning does not match".
fn parse_signature_settings(sig: &str, fallback: &CalibSignature) -> CalibSignature {
    let parts: Vec<&str> = sig.split('|').collect();
    let mut out = fallback.clone();
    if let Some(bin) = parts.get(1).and_then(|b| b.split_once('x')) {
        if let (Ok(x), Ok(y)) = (bin.0.parse(), bin.1.parse()) {
            out.bin_x = x;
            out.bin_y = y;
        }
    }
    if let Some(g) = parts.get(2).and_then(|g| g.strip_prefix('g')) {
        out.gain = g.parse::<i64>().ok().filter(|v| *v >= 0);
    }
    if let Some(o) = parts.get(3).and_then(|o| o.strip_prefix('o')) {
        out.offset_adu = o.parse::<i64>().ok().filter(|v| *v >= 0);
    }
    out.readout_mode = parts
        .get(5)
        .filter(|m| !m.is_empty())
        .map(|m| m.to_string());
    out
}

async fn load_train_events(pool: &SqlitePool, train_id: i64) -> Result<Vec<TrainEvent>> {
    let rows = sqlx::query(
        "SELECT optical_train_id, occurred_at, kind FROM train_events WHERE optical_train_id = ?",
    )
    .bind(train_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| TrainEvent {
            optical_train_id: r.get(0),
            occurred_day: to_days(&r.get::<String, _>(1)),
            kind: r.get(2),
        })
        .collect())
}

/// Write the winning assignment for every light in a class.
///
/// Pinned rows are left alone: a deliberate manual choice must survive the next
/// re-match run, which happens automatically whenever new calibration frames
/// arrive.
async fn persist(
    db: &Db,
    frame_ids: &[i64],
    role: CalibRole,
    winner: &ScoredCandidate,
) -> Result<i64> {
    let (score, rules) = match &winner.eligibility {
        Eligibility::Eligible { score, rules } => (*score, rules),
        Eligibility::Rejected { .. } => return Ok(0),
    };
    let reasons = serde_json::to_string(rules)?;
    let (master_id, group_id) = match winner.candidate.kind {
        CandidateKind::Master => (Some(winner.candidate.id), None),
        CandidateKind::Group => (None, Some(winner.candidate.id)),
    };

    let mut tx = db.write.begin().await?;
    let mut written = 0;
    for &frame_id in frame_ids {
        let result = sqlx::query(
            "INSERT INTO calibration_assignments
                (light_frame_id, role, master_id, group_id, score, reasons_json, matcher_version)
             VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(light_frame_id, role) DO UPDATE SET
                master_id = excluded.master_id, group_id = excluded.group_id,
                score = excluded.score, reasons_json = excluded.reasons_json,
                matcher_version = excluded.matcher_version,
                matched_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
             WHERE calibration_assignments.is_pinned = 0",
        )
        .bind(frame_id)
        .bind(role.as_str())
        .bind(master_id)
        .bind(group_id)
        .bind(score)
        .bind(&reasons)
        .bind(MATCHER_VERSION)
        .execute(&mut *tx)
        .await?;
        written += result.rows_affected() as i64;
    }
    tx.commit().await?;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dimensions_are_recovered_from_a_signature() {
        assert_eq!(
            parse_dimensions("1|1x1|g100|o30|6248x4176|"),
            Some((6248, 4176))
        );
        assert_eq!(parse_dimensions("garbage"), None);
    }

    #[test]
    fn signature_settings_round_trip() {
        let original = CalibSignature {
            camera_id: 1,
            bin_x: 2,
            bin_y: 2,
            gain: Some(120),
            offset_adu: Some(50),
            width_px: 3000,
            height_px: 2000,
            readout_mode: Some("High Gain".into()),
        };
        let key = original.to_key();
        let parsed = CalibSignature {
            camera_id: 1,
            width_px: 3000,
            height_px: 2000,
            ..parse_signature_settings(&key, &original)
        };
        assert_eq!(parsed, original);
    }

    #[test]
    fn a_null_gain_signature_parses_back_to_none_not_minus_one() {
        let sig = CalibSignature {
            camera_id: 1,
            bin_x: 1,
            bin_y: 1,
            gain: None,
            offset_adu: None,
            width_px: 100,
            height_px: 100,
            readout_mode: None,
        };
        let parsed = parse_signature_settings(&sig.to_key(), &sig);
        assert_eq!(parsed.gain, None);
        assert_eq!(parsed.offset_adu, None);
        assert_eq!(parsed.readout_mode, None);
    }

    #[test]
    fn day_conversion_makes_age_a_subtraction() {
        let a = to_days("2026-07-25T00:00:00.000Z");
        let b = to_days("2026-07-27T00:00:00.000Z");
        assert!((b - a - 2.0).abs() < 1e-9);
    }
}
