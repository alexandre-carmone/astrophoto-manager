//! Which master in the library fits a set of lights.
//!
//! Computed on demand and never stored. The answer changes every time a master
//! is imported or retired, nothing downstream depends on it — the lights were
//! calibrated before they arrived — and a stored verdict would only be one more
//! thing to keep in step. What it is for is the *next* calibration: "these are
//! my M 31 lights; which bias and dark do I download for tonight's?"
//!
//! The judgement lives in `astro_core::calibration`; this module only does the
//! indexable part. Lights are bucketed into classes — one per camera setting,
//! exposure and temperature — so a session of 300 subs costs one candidate
//! query per master type, and candidates are every live master *of the same
//! camera*, not only those with an equal signature: a master that differs only
//! in gain is exactly the near miss worth explaining.

use anyhow::{Result, bail};
use astro_core::calibration::{
    CalibClass, CalibSignature, Candidate, ClassSuggestion, LightClass, MasterRef, Roi,
    RoleSuggestion, SuggestResponse, rank,
};
use astro_core::model::MasterType;
use serde::Deserialize;
use sqlx::Row;
use sqlx::sqlite::SqliteRow;

use crate::db::Db;

/// How many runners-up and near misses to keep per master type.
const KEEP: usize = 3;

/// Whose lights to find masters for.
#[derive(Debug, Clone, Copy)]
pub enum Scope {
    Session(i64),
    Project(i64),
    Frame(i64),
}

/// A free-form description of lights not yet in the library: what you are
/// about to shoot, or just shot and have not calibrated.
#[derive(Debug, Clone, Deserialize)]
pub struct LightProfile {
    pub camera_id: i64,
    pub gain: Option<i64>,
    pub offset_adu: Option<i64>,
    #[serde(default = "one")]
    pub bin_x: u32,
    #[serde(default = "one")]
    pub bin_y: u32,
    /// Usually unknown to someone typing a query; filled in from the camera's
    /// lights, then its masters, then its sensor size.
    pub width_px: Option<u32>,
    pub height_px: Option<u32>,
    pub readout_mode: Option<String>,
    pub exposure_s: f64,
    pub set_temp_c: Option<f64>,
    pub ccd_temp_c: Option<f64>,
    /// `YYYY-MM-DD`; today when absent.
    pub date: Option<String>,
}

fn one() -> u32 {
    1
}

/// Suggestions for the lights in a session, a project or one frame.
pub async fn for_scope(db: &Db, scope: Scope) -> Result<SuggestResponse> {
    let (filter, id) = match scope {
        Scope::Session(id) => ("f.session_id = ?", id),
        Scope::Project(id) => (
            "(f.target_id, f.optical_train_id) =
                (SELECT target_id, optical_train_id FROM projects WHERE id = ?)",
            id,
        ),
        Scope::Frame(id) => ("f.id = ?", id),
    };
    // A rejected sub is not going to be calibrated again, so it does not get a
    // say — unless the scope is that one frame.
    let rejected = match scope {
        Scope::Frame(_) => "",
        _ => "AND f.is_rejected = 0",
    };
    let sql = format!(
        "SELECT f.camera_id, c.name, c.is_cooled, c.has_amp_glow, c.dark_max_age_days,
                f.bin_x, f.bin_y, f.gain, f.offset_adu, f.width_px, f.height_px,
                f.readout_mode, AVG(f.exposure_s),
                AVG(f.set_temp_c), COUNT(f.set_temp_c), AVG(f.ccd_temp_c),
                f.roi_x, f.roi_y,
                MIN(f.date_obs_utc), julianday(MAX(f.date_obs_utc)),
                COUNT(*), SUM(f.exposure_s)
         FROM frames f JOIN cameras c ON c.id = f.camera_id
         WHERE f.deleted_at IS NULL {rejected} AND {filter}
         -- Half-degree temperature buckets: a cooler that settles at -9.8 one
         -- night and -10.1 the next is the same class.
         GROUP BY f.calib_sig, round(f.exposure_s, 2),
                  round(COALESCE(f.set_temp_c, f.ccd_temp_c) * 2), f.roi_x, f.roi_y
         ORDER BY c.name, f.gain, f.exposure_s"
    );
    let rows = sqlx::query(&sql).bind(id).fetch_all(&db.read).await?;

    let mut classes = Vec::with_capacity(rows.len());
    for row in &rows {
        classes.push(class_from_row(row));
    }
    suggest(db, classes).await
}

/// Suggestions for lights described by hand rather than found in the library.
pub async fn for_profile(db: &Db, p: &LightProfile) -> Result<SuggestResponse> {
    let camera = sqlx::query(
        "SELECT name, is_cooled, has_amp_glow, dark_max_age_days, sensor_width_px,
                sensor_height_px
         FROM cameras WHERE id = ?",
    )
    .bind(p.camera_id)
    .fetch_optional(&db.read)
    .await?;
    let Some(camera) = camera else {
        bail!("camera {} does not exist", p.camera_id);
    };

    let (width_px, height_px) = match (p.width_px, p.height_px) {
        (Some(w), Some(h)) => (w, h),
        _ => usual_dimensions(db, p, &camera).await?,
    };
    let obs_day: f64 = match &p.date {
        Some(d) => sqlx::query_scalar("SELECT julianday(?)")
            .bind(d)
            .fetch_one(&db.read)
            .await
            .ok()
            .flatten()
            .ok_or_else(|| anyhow::anyhow!("date must be YYYY-MM-DD, got {d:?}"))?,
        None => sqlx::query_scalar("SELECT julianday('now')")
            .fetch_one(&db.read)
            .await?,
    };

    let (set_temp_c, temp_is_setpoint) = match (p.set_temp_c, p.ccd_temp_c) {
        (Some(t), _) => (Some(t), true),
        (None, Some(t)) => (Some(t.round()), false),
        (None, None) => (None, false),
    };
    let built = Built {
        class: CalibClass {
            signature: CalibSignature {
                camera_id: p.camera_id,
                bin_x: p.bin_x,
                bin_y: p.bin_y,
                gain: p.gain,
                offset_adu: p.offset_adu,
                width_px,
                height_px,
                readout_mode: p.readout_mode.clone(),
            },
            roi: None,
            exposure_s: p.exposure_s,
            set_temp_c,
            ccd_temp_c: p.ccd_temp_c,
            temp_is_setpoint,
            obs_day,
            camera_is_cooled: camera.get::<i64, _>(1) == 1,
            camera_has_amp_glow: camera.get::<i64, _>(2) == 1,
            camera_dark_max_age_days: camera.get::<Option<i64>, _>(3).map(|v| v as f64),
        },
        view: LightClass {
            camera_id: p.camera_id,
            camera_name: camera.get(0),
            camera_is_cooled: camera.get::<i64, _>(1) == 1,
            gain: p.gain,
            offset_adu: p.offset_adu,
            bin_x: p.bin_x,
            bin_y: p.bin_y,
            width_px,
            height_px,
            readout_mode: p.readout_mode.clone(),
            exposure_s: p.exposure_s,
            set_temp_c,
            ccd_temp_c: p.ccd_temp_c,
            temp_is_setpoint,
            first_obs_utc: None,
            light_count: 0,
            total_exposure_s: 0.0,
        },
    };
    suggest(db, vec![built]).await
}

/// The best bias and dark for each of a session's light classes, deduplicated:
/// what an export of the session ships when asked to include masters.
pub async fn best_masters(db: &Db, session_id: i64) -> Result<Vec<i64>> {
    let resp = for_scope(db, Scope::Session(session_id)).await?;
    let mut ids: Vec<i64> = Vec::new();
    for c in &resp.classes {
        for best in [&c.bias.best, &c.dark.best].into_iter().flatten() {
            if !ids.contains(&best.master.id) {
                ids.push(best.master.id);
            }
        }
    }
    Ok(ids)
}

// ── Internals ────────────────────────────────────────────────────────────────

/// A class as the rules see it and as the UI shows it.
struct Built {
    class: CalibClass,
    view: LightClass,
}

fn class_from_row(row: &SqliteRow) -> Built {
    let camera_id: i64 = row.get(0);
    let width_px = row.get::<i64, _>(9) as u32;
    let height_px = row.get::<i64, _>(10) as u32;
    let readout_mode: Option<String> = row.get(11);
    let exposure_s: f64 = row.get(12);
    let set_avg: Option<f64> = row.get(13);
    let set_count: i64 = row.get(14);
    let ccd_avg: Option<f64> = row.get(15);

    // A real SET-TEMP on the lights is a setpoint. Without one, the measured
    // sensor temperature, rounded, stands in — matched under the wider
    // tolerance the rules give a derived setpoint.
    let (set_temp_c, temp_is_setpoint) = match (set_count > 0, set_avg, ccd_avg) {
        (true, Some(t), _) => (Some(round1(t)), true),
        (_, _, Some(t)) => (Some(t.round()), false),
        _ => (None, false),
    };
    let roi = match (row.get::<Option<i64>, _>(16), row.get::<Option<i64>, _>(17)) {
        (Some(x), Some(y)) => Some(Roi {
            x: x as u32,
            y: y as u32,
        }),
        _ => None,
    };

    let signature = CalibSignature {
        camera_id,
        bin_x: row.get::<i64, _>(5) as u32,
        bin_y: row.get::<i64, _>(6) as u32,
        gain: row.get(7),
        offset_adu: row.get(8),
        width_px,
        height_px,
        readout_mode: readout_mode.clone(),
    };
    let camera_is_cooled = row.get::<i64, _>(2) == 1;
    Built {
        view: LightClass {
            camera_id,
            camera_name: row.get(1),
            camera_is_cooled,
            gain: signature.gain,
            offset_adu: signature.offset_adu,
            bin_x: signature.bin_x,
            bin_y: signature.bin_y,
            width_px,
            height_px,
            readout_mode,
            exposure_s: round2(exposure_s),
            set_temp_c,
            ccd_temp_c: ccd_avg.map(round1),
            temp_is_setpoint,
            first_obs_utc: row.get(18),
            light_count: row.get(20),
            total_exposure_s: row.get(21),
        },
        class: CalibClass {
            signature,
            roi,
            exposure_s,
            set_temp_c,
            ccd_temp_c: ccd_avg,
            temp_is_setpoint,
            // The most recent night: a master is chosen for the next
            // calibration, so its age is reckoned against where the lights got
            // to, not where they started.
            obs_day: row.get(19),
            camera_is_cooled,
            camera_has_amp_glow: row.get::<i64, _>(3) == 1,
            camera_dark_max_age_days: row.get::<Option<i64>, _>(4).map(|v| v as f64),
        },
    }
}

async fn suggest(db: &Db, classes: Vec<Built>) -> Result<SuggestResponse> {
    let cfg = db.match_config().await;
    let mut out = Vec::with_capacity(classes.len());
    for built in classes {
        let mut roles = Vec::with_capacity(2);
        for kind in MasterType::ALL {
            let rows = sqlx::query(
                "SELECT id, bin_x, bin_y, gain, offset_adu, width_px, height_px, readout_mode,
                        exposure_s, set_temp_c, ccd_temp_c,
                        julianday(COALESCE(obs_start_utc, created_at)),
                        source_frame_count, is_scalable, name, obs_start_utc, file_size
                 FROM masters
                 WHERE master_type = ? AND camera_id = ? AND is_retired = 0",
            )
            .bind(kind.as_str())
            .bind(built.class.signature.camera_id)
            .fetch_all(&db.read)
            .await?;

            let candidates: Vec<Candidate> = rows
                .iter()
                .map(|r| candidate_from_row(r, built.class.signature.camera_id))
                .collect();
            let ranked = rank(&built.class, candidates, kind, &cfg);
            roles.push(RoleSuggestion::from_ranked(ranked, KEEP, |id| {
                rows.iter()
                    .find(|r| r.get::<i64, _>(0) == id)
                    .map(|r| master_ref(r, kind))
            }));
        }
        let dark = roles.pop().unwrap_or_default();
        let bias = roles.pop().unwrap_or_default();
        out.push(ClassSuggestion {
            class: built.view,
            bias,
            dark,
        });
    }
    Ok(SuggestResponse { classes: out })
}

fn candidate_from_row(r: &SqliteRow, camera_id: i64) -> Candidate {
    let set: Option<f64> = r.get(9);
    let ccd: Option<f64> = r.get(10);
    Candidate {
        id: r.get(0),
        signature: CalibSignature {
            camera_id,
            bin_x: r.get::<i64, _>(1) as u32,
            bin_y: r.get::<i64, _>(2) as u32,
            gain: r.get(3),
            offset_adu: r.get(4),
            width_px: r.get::<i64, _>(5) as u32,
            height_px: r.get::<i64, _>(6) as u32,
            readout_mode: r.get(7),
        },
        exposure_s: r.get(8),
        // Most stacking tools keep CCD-TEMP and drop SET-TEMP; the rounded
        // measured temperature then stands in, under the wider tolerance.
        set_temp_c: set.or(ccd.map(f64::round)),
        ccd_temp_c: ccd,
        temp_is_setpoint: set.is_some(),
        obs_day: r.get(11),
        frame_count: r.get(12),
        is_scalable: r.get::<i64, _>(13) == 1,
    }
}

fn master_ref(r: &SqliteRow, kind: MasterType) -> MasterRef {
    MasterRef {
        id: r.get(0),
        master_type: kind,
        name: r.get(14),
        exposure_s: r.get(8),
        set_temp_c: r.get(9),
        ccd_temp_c: r.get(10),
        frame_count: r.get(12),
        is_scalable: r.get::<i64, _>(13) == 1,
        obs_start_utc: r.get(15),
        file_size: r.get(16),
    }
}

/// The frame size a hand-written query most likely means.
async fn usual_dimensions(db: &Db, p: &LightProfile, camera: &SqliteRow) -> Result<(u32, u32)> {
    for sql in [
        "SELECT width_px, height_px FROM frames
         WHERE camera_id = ? AND bin_x = ? AND bin_y = ? AND deleted_at IS NULL
         GROUP BY 1, 2 ORDER BY COUNT(*) DESC LIMIT 1",
        "SELECT width_px, height_px FROM masters
         WHERE camera_id = ? AND bin_x = ? AND bin_y = ? AND is_retired = 0
         GROUP BY 1, 2 ORDER BY COUNT(*) DESC LIMIT 1",
    ] {
        let found: Option<(i64, i64)> = sqlx::query_as(sql)
            .bind(p.camera_id)
            .bind(p.bin_x as i64)
            .bind(p.bin_y as i64)
            .fetch_optional(&db.read)
            .await?;
        if let Some((w, h)) = found {
            return Ok((w as u32, h as u32));
        }
    }
    match (camera.get::<Option<i64>, _>(4), camera.get::<Option<i64>, _>(5)) {
        (Some(w), Some(h)) => Ok(((w as u32) / p.bin_x, (h as u32) / p.bin_y)),
        _ => bail!(
            "nothing in the library says what size this camera's frames are; \
             give width_px and height_px"
        ),
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::tests::{Harness, as_cards};
    use crate::masterimport::{self, MasterImport};

    fn light(date: &str) -> Vec<(&'static str, String)> {
        vec![
            ("IMAGETYP", "'Light Frame'".to_string()),
            ("DATE-OBS", format!("'{date}'")),
            ("EXPTIME", "300.0".to_string()),
            ("GAIN", "100".to_string()),
            ("OFFSET", "30".to_string()),
            ("SET-TEMP", "-10.0".to_string()),
            ("CCD-TEMP", "-10.0".to_string()),
            ("FILTER", "'Ha'".to_string()),
            ("OBJECT", "'M 31'".to_string()),
            ("INSTRUME", "'ZWO ASI2600MM Pro'".to_string()),
            ("TELESCOP", "'Esprit 100'".to_string()),
        ]
    }

    fn master(kind: &str, exposure: &str, date: &str) -> Vec<(&'static str, String)> {
        vec![
            ("IMAGETYP", format!("'{kind}'")),
            ("DATE-OBS", format!("'{date}'")),
            ("EXPTIME", exposure.to_string()),
            ("GAIN", "100".to_string()),
            ("OFFSET", "30".to_string()),
            ("CCD-TEMP", "-10.0".to_string()),
            ("INSTRUME", "'ZWO ASI2600MM Pro'".to_string()),
            ("STACKCNT", "30".to_string()),
        ]
    }

    async fn import_master(h: &Harness, name: &str, cards: &[(&'static str, String)]) -> i64 {
        let path = h.write_frame_with(name, &as_cards(cards), |_| 500);
        match masterimport::import(&h.state, &path, name, &MasterImport::default())
            .await
            .unwrap()
        {
            masterimport::Outcome::Imported { master_id, .. } => master_id,
            other => panic!("{other:?}"),
        }
    }

    async fn session_ids(h: &Harness) -> Vec<i64> {
        sqlx::query_scalar("SELECT DISTINCT session_id FROM frames ORDER BY 1")
            .fetch_all(&h.state.db.read)
            .await
            .unwrap()
    }

    /// The point of the shared library: one master dark serves the lights of
    /// two different nights, with no copying and no session in sight.
    #[tokio::test]
    async fn one_master_dark_fits_the_lights_of_two_nights() {
        let h = Harness::new().await;
        h.write_frame("n1/a.fits", &as_cards(&light("2026-07-25T22:00:00.000")));
        h.write_frame("n2/a.fits", &as_cards(&light("2026-08-12T22:00:00.000")));
        h.scan().await.unwrap();
        let dark = import_master(&h, "dark.fits", &master("Master Dark", "300.0", "2026-06-01T12:00:00")).await;
        let bias = import_master(&h, "bias.fits", &master("Master Bias", "0.001", "2026-06-01T12:00:00")).await;

        let sessions = session_ids(&h).await;
        assert_eq!(sessions.len(), 2);
        assert_eq!(best_masters(&h.state.db, sessions[0]).await.unwrap().len(), 2);
        for session in sessions {
            let resp = for_scope(&h.state.db, Scope::Session(session)).await.unwrap();
            assert_eq!(resp.classes.len(), 1);
            let c = &resp.classes[0];
            assert_eq!(c.dark.best.as_ref().map(|s| s.master.id), Some(dark), "{c:?}");
            assert_eq!(c.bias.best.as_ref().map(|s| s.master.id), Some(bias), "{c:?}");
            assert_eq!(c.class.light_count, 1);
        }
    }

    #[tokio::test]
    async fn a_dark_past_the_age_limit_is_a_near_miss_with_its_reason() {
        let h = Harness::new().await;
        h.write_frame("a.fits", &as_cards(&light("2026-07-25T22:00:00.000")));
        h.scan().await.unwrap();
        import_master(&h, "old.fits", &master("Master Dark", "300.0", "2025-01-01T12:00:00")).await;

        let session = session_ids(&h).await[0];
        let resp = for_scope(&h.state.db, Scope::Session(session)).await.unwrap();
        let dark = &resp.classes[0].dark;
        assert!(dark.best.is_none(), "{dark:?}");
        assert_eq!(dark.near_misses.len(), 1);
        assert_eq!(dark.near_misses[0].rule, "age");
        assert!(dark.near_misses[0].why.contains("day limit"), "{dark:?}");
    }

    #[tokio::test]
    async fn a_master_with_another_gain_is_explained_not_hidden() {
        let h = Harness::new().await;
        h.write_frame("a.fits", &as_cards(&light("2026-07-25T22:00:00.000")));
        h.scan().await.unwrap();
        let mut cards = master("Master Dark", "300.0", "2026-07-01T12:00:00");
        cards[3] = ("GAIN", "0".to_string());
        import_master(&h, "g0.fits", &cards).await;

        let session = session_ids(&h).await[0];
        let resp = for_scope(&h.state.db, Scope::Session(session)).await.unwrap();
        let dark = &resp.classes[0].dark;
        assert!(dark.best.is_none());
        assert!(dark.near_misses[0].why.contains("gain"), "{dark:?}");
    }

    #[tokio::test]
    async fn retired_masters_are_never_suggested() {
        let h = Harness::new().await;
        h.write_frame("a.fits", &as_cards(&light("2026-07-25T22:00:00.000")));
        h.scan().await.unwrap();
        let dark = import_master(&h, "dark.fits", &master("Master Dark", "300.0", "2026-07-01T12:00:00")).await;
        sqlx::query("UPDATE masters SET is_retired = 1 WHERE id = ?")
            .bind(dark)
            .execute(&h.state.db.write)
            .await
            .unwrap();

        let session = session_ids(&h).await[0];
        let resp = for_scope(&h.state.db, Scope::Session(session)).await.unwrap();
        assert!(resp.classes[0].dark.best.is_none());
        assert!(resp.classes[0].dark.near_misses.is_empty());
    }

    #[tokio::test]
    async fn a_project_and_a_hand_written_profile_find_the_same_master() {
        let h = Harness::new().await;
        h.write_frame("a.fits", &as_cards(&light("2026-07-25T22:00:00.000")));
        h.scan().await.unwrap();
        let dark = import_master(&h, "dark.fits", &master("Master Dark", "300.0", "2026-07-01T12:00:00")).await;

        let project: i64 = h.one("SELECT id FROM projects").await;
        let resp = for_scope(&h.state.db, Scope::Project(project)).await.unwrap();
        assert_eq!(resp.classes[0].dark.best.as_ref().unwrap().master.id, dark);

        let camera: i64 = h.one("SELECT id FROM cameras").await;
        let resp = for_profile(
            &h.state.db,
            &LightProfile {
                camera_id: camera,
                gain: Some(100),
                offset_adu: Some(30),
                bin_x: 1,
                bin_y: 1,
                width_px: None,
                height_px: None,
                readout_mode: None,
                exposure_s: 300.0,
                set_temp_c: Some(-10.0),
                ccd_temp_c: None,
                date: Some("2026-07-26".into()),
            },
        )
        .await
        .unwrap();
        assert_eq!(resp.classes[0].dark.best.as_ref().unwrap().master.id, dark);
        assert_eq!(resp.classes[0].class.width_px, 16, "dimensions come from the lights");
    }
}
