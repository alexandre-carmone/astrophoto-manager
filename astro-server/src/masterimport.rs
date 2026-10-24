//! Importing a master bias or master dark into the shared library.
//!
//! The library keeps masters, never the frames they were built from: the
//! stacking happened in the same tool that calibrated the lights. This module
//! takes a file the user hands us, works out what it is, files it under
//! `data/masters/` and writes the row. `built_by` records where it came from.
//!
//! Only bias and darks are accepted. Both describe the camera, so one master
//! serves every session and every project shot with the same settings — that is
//! why they are worth keeping. A master flat describes one night's optics and is
//! refused with that reason.
//!
//! # What the user has to assert, and why
//!
//! Two things cannot be read reliably from a FITS header and are therefore
//! inputs:
//!
//!   * **the type** — `IMAGETYP` on a master is whatever the stacking tool felt
//!     like writing. `Master Dark`, `MASTER BIAS`, `Dark`, or nothing at all.
//!     [`headers::master_type_from_image_type`] handles the spellings we have
//!     seen and the user overrides the rest.
//!   * **`is_bias_subtracted`** — nothing in a header reliably records this. It
//!     decides whether the master may be scaled to another exposure, so guessing
//!     it wrong produces a plausible dark with the bias pedestal scaled along
//!     with the dark current.
//!
//! # The failure this module works hardest to prevent
//!
//! A master whose `calib_sig` matches no light is not an error anywhere: the
//! lookup's `WHERE calib_sig = ?` simply returns nothing, and the user is left
//! with a file that visibly imported and is never suggested. A master stripped
//! of `INSTRUME` is the usual cause, `GAIN` the next — an unknown gain becomes
//! `-1` in the signature, which matches only other frames with an unknown gain.
//!
//! Two defences. A master with no camera in its header is *refused* rather than
//! filed under "Unknown camera", where it would match nothing forever. And every
//! import counts the lights that share its signature and says so, so a master
//! that will never be suggested says it at import time rather than at 2 a.m.

use std::path::Path;

use anyhow::{Context, Result, bail};
use astro_core::calibration::CalibSignature;
use astro_core::fits;
use astro_core::headers::{self, FrameMeta};
use astro_core::model::{FrameType, MasterType, TempSource};
use astro_core::stats::{self, ThumbOptions};
use serde::{Deserialize, Serialize};
use sqlx::Row;

use crate::AppState;
use crate::{library, resolve};

/// Everything the user asserts about a master we are about to file.
///
/// All optional. Anything left out is read from the header, and anything the
/// header does not answer either becomes a warning or — where getting it wrong
/// would be silent — a refusal.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MasterImport {
    /// Overrides `IMAGETYP`. Required when the header says nothing usable.
    pub master_type: Option<MasterType>,
    pub name: Option<String>,
    pub notes: Option<String>,
    /// Whether the bias pedestal has already been removed. Only a
    /// bias-subtracted dark may be scaled to another exposure.
    #[serde(default)]
    pub is_bias_subtracted: bool,
    /// Allow this dark to be suggested for a different exposure. Refused unless
    /// `is_bias_subtracted`, because scaling a master that still holds its
    /// pedestal scales the pedestal too.
    #[serde(default)]
    pub is_scalable: bool,
    /// How many frames went into it. Unknown counts as a thin set when masters
    /// are ranked, so it is worth supplying when the header lost it.
    pub source_frame_count: Option<i64>,
    /// Free text: `siril`, `pixinsight`, `wbpp`, `nina`. Defaults to `imported`.
    pub built_by: Option<String>,

    // ── Escape hatches for headers a stacking tool stripped ──────────────────
    /// Use this camera instead of resolving `INSTRUME`.
    pub camera_id: Option<i64>,
    /// Sensor gain, when `GAIN` is missing. Part of the calibration signature,
    /// so a wrong value here is a master that matches nothing.
    pub gain: Option<i64>,
    /// Sensor offset, when `OFFSET`/`BLKLEVEL` is missing.
    pub offset_adu: Option<i64>,
    /// Exposure, when `EXPTIME` is missing. A dark without one cannot be
    /// matched to anything, so it is required for a dark whose header lost it.
    pub exposure_s: Option<f64>,
    /// Sensor temperature, when neither `SET-TEMP` nor `CCD-TEMP` survived. A
    /// cooled camera's darks are matched on it.
    pub set_temp_c: Option<f64>,
}

impl MasterImport {
    /// Reject what cannot work, before a CHECK constraint or a silent no-match
    /// does it in language nobody can act on.
    pub fn validate(&self) -> Result<()> {
        if self.is_scalable && !self.is_bias_subtracted {
            bail!(
                "a master can only be scaled to another exposure once its bias pedestal has \
                 been removed — scaling one that still contains the pedestal scales the \
                 pedestal too, which looks like a slightly wrong dark rather than an error"
            );
        }
        if self.is_scalable && self.master_type == Some(MasterType::Bias) {
            bail!("only a master dark can be scaled to another exposure; this one is a bias");
        }
        Ok(())
    }
}

/// What became of one file.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "outcome", rename_all = "lowercase")]
pub enum Outcome {
    Imported {
        master_id: i64,
        master_type: MasterType,
        /// Things that will not stop the import but will stop the master being
        /// suggested. Shown verbatim.
        warnings: Vec<String>,
    },
    /// The same bytes are already in the library.
    Duplicate {
        master_id: i64,
        master_type: MasterType,
    },
}

/// Read the header, decode the pixels, and render the preview — one pass, off
/// the async runtime.
struct Decoded {
    meta: FrameMeta,
    cards: Vec<fits::Card>,
    width: usize,
    height: usize,
    bitpix: i64,
    file_size: i64,
    /// Mean of every sample, in whatever units the file is in.
    mean_level: f64,
    thumb: Option<Vec<u8>>,
}

/// Import one file as a master.
///
/// The source is copied, never moved: it is the user's file and it may well be
/// the only copy of a dark library.
pub async fn import(
    state: &AppState,
    source: &Path,
    filename: &str,
    req: &MasterImport,
) -> Result<Outcome> {
    req.validate()?;

    // Hash before decoding. A re-import of a master already in the library is
    // the common case when a user points at their masters folder twice, and it
    // should cost one read rather than a full decode and a thumbnail.
    let hash = {
        let path = source.to_path_buf();
        tokio::task::spawn_blocking(move || library::hash_file(&path)).await??
    };

    if let Some(row) = sqlx::query("SELECT id, master_type FROM masters WHERE content_hash = ?")
        .bind(&hash)
        .fetch_optional(&state.db.read)
        .await?
    {
        let master_type: String = row.get(1);
        return Ok(Outcome::Duplicate {
            master_id: row.get(0),
            master_type: master_type.parse().unwrap_or(MasterType::Dark),
        });
    }
    let as_frame: Option<i64> = sqlx::query_scalar("SELECT id FROM frames WHERE content_hash = ?")
        .bind(&hash)
        .fetch_optional(&state.db.read)
        .await?;
    if let Some(frame_id) = as_frame {
        bail!("{filename} is already in the library as light frame #{frame_id}, not a master");
    }

    let decoded = {
        let _permit = state.ingest.cpu_permit().await;
        let path = source.to_path_buf();
        let hint = filename.to_string();
        tokio::task::spawn_blocking(move || decode(&path, &hint)).await??
    };

    let meta = &decoded.meta;
    let mut warnings: Vec<String> = Vec::new();

    // ── What kind of master is this ─────────────────────────────────────────

    let master_type = match req.master_type {
        Some(t) => t,
        None => match meta.frame_type {
            Some(FrameType::Dark) => MasterType::Dark,
            Some(FrameType::Bias) => MasterType::Bias,
            // Recognised and refused, which is a different answer from
            // "unrecognised, tell me what this is".
            Some(FrameType::Flat | FrameType::DarkFlat) => bail!(
                "{filename} is a master flat. Flats are not kept: a flat only fits the night \
                 it was shot, and it was applied before the lights were imported."
            ),
            Some(FrameType::Light) => bail!(
                "{filename} says it is a light frame, not a master. If it really is a master, \
                 choose its type explicitly; if it is a calibrated light, import it into a \
                 session."
            ),
            None => bail!(
                "cannot tell whether {filename} is a master bias or a master dark — its \
                 IMAGETYP is {}. Choose the type explicitly.",
                match &meta.imagetyp_text {
                    Some(t) => format!("{t:?}"),
                    None => "missing".to_string(),
                }
            ),
        },
    };
    if req.is_scalable && master_type != MasterType::Dark {
        bail!("only a master dark can be scaled to another exposure; this one is a {master_type}");
    }

    // ── Camera ──────────────────────────────────────────────────────────────

    // A master with no camera would resolve to "Unknown camera", whose
    // `calib_sig` matches no real light — an import that works and a master that
    // is never suggested. Refusing here is the only point at which that is
    // visible.
    let camera_id = match req.camera_id {
        Some(id) => {
            let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM cameras WHERE id = ?")
                .bind(id)
                .fetch_optional(&state.db.read)
                .await?;
            exists.ok_or_else(|| anyhow::anyhow!("camera {id} does not exist"))?
        }
        None if meta.instrument_text.is_none() => bail!(
            "{filename} has no INSTRUME card, so there is no way to tell which camera it \
             belongs to. A master filed under the wrong camera is never suggested for \
             anything and never reports an error — say which camera this is."
        ),
        None => resolve::get_or_create_camera(&state.db, meta).await?,
    };
    let camera = resolve::camera_info(&state.db.read, camera_id).await?;

    // ── Exposure and temperature ────────────────────────────────────────────

    let exposure_s = req.exposure_s.or(meta.exposure_s).filter(|e| *e > 0.0);
    if master_type == MasterType::Dark && exposure_s.is_none() {
        bail!(
            "{filename} records no exposure time, and a dark is matched on its exposure. \
             Say how long its frames were."
        );
    }
    // A bias has no meaningful exposure; storing the stacking tool's 0.0001 s
    // would only invite comparisons.
    let exposure_s = exposure_s.filter(|_| master_type == MasterType::Dark);

    let (set_temp_c, temp_source) = match (req.set_temp_c, meta.set_temp_c, meta.ccd_temp_c) {
        (Some(t), _, _) => (Some(t), TempSource::User),
        (None, Some(t), _) => (Some(t), TempSource::Set),
        (None, None, Some(_)) => (None, TempSource::Ccd),
        (None, None, None) => (None, TempSource::None),
    };
    if master_type == MasterType::Dark && temp_source == TempSource::None {
        warnings.push(if camera.is_cooled {
            "no SET-TEMP or CCD-TEMP: a cooled camera's darks are matched on temperature, \
             so this one fits nothing until its temperature is set"
                .to_string()
        } else {
            "no CCD-TEMP: this dark cannot be checked against an uncooled camera's lights, \
             so it is ranked below any dark that can"
                .to_string()
        });
    }

    // ── The signature ───────────────────────────────────────────────────────

    let gain = req.gain.or(meta.gain);
    let offset_adu = req.offset_adu.or(meta.offset_adu);
    if gain.is_none() {
        warnings.push(
            "no GAIN card: this master will only fit lights whose gain is also unknown".into(),
        );
    }
    if offset_adu.is_none() {
        warnings.push(
            "no OFFSET card: this master will only fit lights whose offset is also unknown"
                .into(),
        );
    }

    // Built by the same struct the matching rules use, whose `to_key` is
    // contractually identical to the `calib_sig` generated columns. It is only
    // used for the count below: the row's own `calib_sig` is generated.
    let calib_sig = CalibSignature {
        camera_id,
        bin_x: meta.bin_x,
        bin_y: meta.bin_y,
        gain,
        offset_adu,
        width_px: decoded.width as u32,
        height_px: decoded.height as u32,
        readout_mode: meta.readout_mode.clone(),
    }
    .to_key();

    // The check that turns "imported fine, never suggested" into a sentence at
    // import time.
    let matching_lights: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM frames WHERE deleted_at IS NULL AND calib_sig = ?",
    )
    .bind(&calib_sig)
    .fetch_one(&state.db.read)
    .await?;
    if matching_lights == 0 {
        warnings.push(format!(
            "no light in the library shares this master's camera settings ({calib_sig}) \
             yet, so it will not be suggested until one does"
        ));
    }

    let obs_utc = meta.date_obs_utc.clone();
    if obs_utc.is_none() {
        warnings.push(
            "no DATE-OBS, so this master's age is measured from when it was imported \
             rather than when it was shot"
                .into(),
        );
    }

    let source_frame_count = req.source_frame_count.or(meta.stack_count);
    if source_frame_count.is_none() {
        warnings.push(
            "the number of frames stacked into this master is unknown, so it is ranked \
             as a thin set"
                .into(),
        );
    }

    // ── The file, then the row ──────────────────────────────────────────────

    let detail = detail_slug(meta, exposure_s, set_temp_c.or(meta.ccd_temp_c));
    let relative = library::master_path(&library::MasterPathParts {
        master_type,
        camera: &camera.name,
        bin_x: meta.bin_x as i64,
        bin_y: meta.bin_y as i64,
        gain,
        offset_adu,
        readout_mode: meta.readout_mode.as_deref(),
        detail: &detail,
        content_hash: &hash,
    });

    let placed = {
        let root = state.config.library_root.clone();
        let staging = state.config.staging_dir();
        let from = source.to_path_buf();
        let dest = relative.clone();
        let expected = hash.clone();
        tokio::task::spawn_blocking(move || {
            library::materialize(&root, &staging, &from, &dest, &expected, false)
        })
        .await??
    };
    tracing::debug!(?placed, path = %relative.display(), "filed an imported master");
    let relative = relative.to_string_lossy().to_string();

    let thumb_state = match &decoded.thumb {
        Some(bytes) => {
            let thumb_rel = library::thumb_path(&hash);
            library::write_atomic(&state.config.library_root, &thumb_rel, bytes)?;
            "ok"
        }
        None => "skipped",
    };

    let built_by = req.built_by.as_deref().unwrap_or("imported");

    let master_id = match insert_master(
        state,
        &InsertMaster {
            master_type,
            name: req.name.as_deref(),
            path: &relative,
            hash: &hash,
            original_path: &source.to_string_lossy(),
            camera_id,
            gain,
            offset_adu,
            exposure_s,
            set_temp_c,
            temp_source,
            req,
            source_frame_count,
            built_by,
            obs_utc: obs_utc.as_deref(),
            thumb_state,
            decoded: &decoded,
        },
    )
    .await
    {
        Ok(id) => id,
        Err(e) => {
            // A file with no row is the one thing nothing would ever clean up.
            let _ = std::fs::remove_file(state.config.library_root.join(&relative));
            library::prune_empty_parents(&state.config.library_root, &relative);
            return Err(e);
        }
    };

    tracing::info!(master_id, %master_type, camera = %camera.name, "imported a master");
    Ok(Outcome::Imported {
        master_id,
        master_type,
        warnings,
    })
}

struct InsertMaster<'a> {
    master_type: MasterType,
    name: Option<&'a str>,
    path: &'a str,
    hash: &'a str,
    original_path: &'a str,
    camera_id: i64,
    gain: Option<i64>,
    offset_adu: Option<i64>,
    exposure_s: Option<f64>,
    set_temp_c: Option<f64>,
    temp_source: TempSource,
    req: &'a MasterImport,
    source_frame_count: Option<i64>,
    built_by: &'a str,
    obs_utc: Option<&'a str>,
    thumb_state: &'a str,
    decoded: &'a Decoded,
}

/// The row and its header archive, in one transaction.
async fn insert_master(state: &AppState, m: &InsertMaster<'_>) -> Result<i64> {
    let meta = &m.decoded.meta;
    let mut tx = state.db.write.begin().await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO masters
            (master_type, name, path, content_hash, file_size, original_path, camera_id,
             bin_x, bin_y, gain, offset_adu, readout_mode, width_px, height_px,
             exposure_s, set_temp_c, ccd_temp_c, temp_source, mean_level_adu,
             is_bias_subtracted, is_scalable, source_frame_count, built_by,
             obs_start_utc, obs_end_utc, bitpix, bayer_pattern, row_order,
             thumb_state, notes)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                 ?, ?, ?, ?, ?, ?, ?)
         RETURNING id",
    )
    .bind(m.master_type.as_str())
    .bind(m.name)
    .bind(m.path)
    .bind(m.hash)
    .bind(m.decoded.file_size)
    .bind(m.original_path)
    .bind(m.camera_id)
    .bind(meta.bin_x as i64)
    .bind(meta.bin_y as i64)
    .bind(m.gain)
    .bind(m.offset_adu)
    .bind(&meta.readout_mode)
    .bind(m.decoded.width as i64)
    .bind(m.decoded.height as i64)
    .bind(m.exposure_s)
    .bind(m.set_temp_c)
    .bind(meta.ccd_temp_c)
    .bind(m.temp_source.as_str())
    .bind(m.decoded.mean_level)
    .bind(m.req.is_bias_subtracted as i64)
    .bind(m.req.is_scalable as i64)
    .bind(m.source_frame_count)
    .bind(m.built_by)
    .bind(m.obs_utc)
    .bind(m.obs_utc)
    .bind(m.decoded.bitpix)
    .bind(meta.bayer_pattern.map(|b| b.as_str()))
    .bind(meta.row_order.map(|r| r.as_str()))
    .bind(m.thumb_state)
    .bind(&m.req.notes)
    .fetch_one(&mut *tx)
    .await
    .context("recording the imported master")?;

    for card in &m.decoded.cards {
        sqlx::query(
            "INSERT INTO master_headers (master_id, card_index, keyword, value, comment)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(card.index as i64)
        .bind(&card.keyword)
        .bind(&card.value)
        .bind(&card.comment)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(id)
}

// ── Reading the file ─────────────────────────────────────────────────────────

fn decode(path: &Path, filename: &str) -> Result<Decoded> {
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let map = unsafe { memmap2::Mmap::map(&file) }?;
    let header = fits::parse_header(&map).context("parsing the FITS header")?;

    if header.get_bool("ZIMAGE").unwrap_or(false) {
        bail!("tile-compressed FITS is not supported; run `funpack` on it first");
    }
    let spec = fits::image_spec(&header).context("reading the geometry")?;
    // Bias and dark current are per-pixel properties of the sensor; an RGB
    // master has been debayered and no longer lines up with any CFA light.
    if spec.planes != 1 {
        bail!(
            "{filename} has NAXIS3 = {}; a master bias or dark is a single plane, \
             exactly as the sensor read it out. Export it before debayering.",
            spec.planes
        );
    }

    let needed = header.data_offset + spec.data_bytes();
    if map.len() < needed {
        bail!(
            "{filename} is {} bytes but its header describes {needed}: the file is \
             truncated or still being written",
            map.len()
        );
    }

    let meta = headers::extract(&header, Some(filename));
    let image = fits::read_image(&map, &header).context("reading the pixels")?;

    let mean_level = if image.data.is_empty() {
        0.0
    } else {
        image.data.iter().map(|v| *v as f64).sum::<f64>() / image.data.len() as f64
    };

    // A preview is a nicety, not a reason to refuse the import: a master that
    // renders badly is still a perfectly good master.
    let thumb = stats::render_thumbnail(
        &image,
        &ThumbOptions {
            row_order: meta.row_order,
            bayer: meta.bayer_pattern,
            ..Default::default()
        },
    )
    .map_err(|e| tracing::warn!(error = %e, "no thumbnail for imported master {filename}"))
    .ok();

    Ok(Decoded {
        meta,
        cards: header.cards,
        width: spec.width,
        height: spec.height,
        bitpix: spec.bitpix.code(),
        file_size: map.len() as i64,
        mean_level,
        thumb,
    })
}

/// The filename's descriptive middle: what tells two masters in the same
/// settings directory apart.
fn detail_slug(meta: &FrameMeta, exposure_s: Option<f64>, temp_c: Option<f64>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(e) = exposure_s {
        parts.push(library::exposure_slug(e));
    }
    if let Some(t) = temp_c {
        parts.push(format!("{}C", library::temp_slug(t)));
    }
    parts.push(format!("b{}x{}", meta.bin_x, meta.bin_y));
    parts.join("_")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::tests::{Harness, as_cards};

    /// The cards a master carries once a stacking tool has written it: the
    /// signature-bearing ones survive and `IMAGETYP` names the master.
    fn master_cards(kind: &str, exposure: &str) -> Vec<(&'static str, String)> {
        vec![
            ("IMAGETYP", format!("'{kind}'")),
            ("DATE-OBS", "'2026-07-25T20:00:00.000'".to_string()),
            ("EXPTIME", exposure.to_string()),
            ("GAIN", "100".to_string()),
            ("OFFSET", "30".to_string()),
            ("XBINNING", "1".to_string()),
            ("YBINNING", "1".to_string()),
            ("CCD-TEMP", "-10.0".to_string()),
            ("INSTRUME", "'ZWO ASI2600MM Pro'".to_string()),
            ("STACKCNT", "40".to_string()),
        ]
    }

    /// A calibrated light that shares the fixture master's signature exactly —
    /// same camera, binning, gain, offset and dimensions.
    fn light_cards() -> Vec<(&'static str, String)> {
        let mut cards = master_cards("Light Frame", "300.0");
        cards.retain(|(k, _)| *k != "STACKCNT");
        cards.push(("SET-TEMP", "-10.0".to_string()));
        cards.push(("OBJECT", "'M 31'".to_string()));
        cards.push(("FILTER", "'Ha'".to_string()));
        cards.push(("TELESCOP", "'Esprit 100'".to_string()));
        cards
    }

    fn dark_request() -> MasterImport {
        MasterImport {
            is_bias_subtracted: true,
            is_scalable: true,
            built_by: Some("siril".into()),
            ..Default::default()
        }
    }

    async fn import_file(h: &Harness, name: &str, cards: &[(&'static str, String)], req: &MasterImport) -> Result<Outcome> {
        let path = h.write_frame_with(name, &as_cards(cards), |_| 600);
        import(&h.state, &path, name, req).await
    }

    #[tokio::test]
    async fn a_master_dark_is_filed_in_the_shared_library_and_recorded() {
        let h = Harness::new().await;
        let path = h.write_frame_with(
            "master_dark.fits",
            &as_cards(&master_cards("Master Dark", "300.0")),
            |_| 600,
        );

        let outcome = import(&h.state, &path, "master_dark.fits", &dark_request())
            .await
            .unwrap();
        let Outcome::Imported {
            master_id,
            master_type,
            ..
        } = outcome
        else {
            panic!("expected an import, got {outcome:?}");
        };
        assert_eq!(master_type, MasterType::Dark);

        let row = sqlx::query(
            "SELECT path, master_type, is_bias_subtracted, is_scalable,
                    source_frame_count, built_by, exposure_s, set_temp_c, ccd_temp_c,
                    temp_source, thumb_state, content_hash, mean_level_adu
             FROM masters WHERE id = ?",
        )
        .bind(master_id)
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();

        let relative: String = row.get(0);
        assert!(
            relative.starts_with("data/masters/dark/zwo-asi2600mm-pro/b1x1_g100_o30/"),
            "a master belongs to no session, so it is filed in the shared tree, not at {relative}"
        );
        assert_eq!(row.get::<String, _>(1), "dark");
        assert_eq!(row.get::<i64, _>(2), 1);
        assert_eq!(row.get::<i64, _>(3), 1);
        // Read from STACKCNT, not asserted by the user.
        assert_eq!(row.get::<Option<i64>, _>(4), Some(40));
        assert_eq!(row.get::<String, _>(5), "siril");
        assert_eq!(row.get::<Option<f64>, _>(6), Some(300.0));
        // No SET-TEMP in the header: the setpoint stays unknown and the measured
        // temperature is kept for what it is.
        assert_eq!(row.get::<Option<f64>, _>(7), None);
        assert_eq!(row.get::<Option<f64>, _>(8), Some(-10.0));
        assert_eq!(row.get::<String, _>(9), "ccd");
        assert_eq!(row.get::<f64, _>(12), 600.0);

        // The file is really there, and the original is untouched.
        assert!(h.state.config.library_root.join(&relative).exists());
        assert!(path.exists(), "the user's own copy was moved or deleted");

        // A master gets a preview like a frame does, keyed by the same hash, so
        // `/api/thumb/:hash` serves it with no special case.
        assert_eq!(row.get::<String, _>(10), "ok");
        let hash: String = row.get(11);
        assert!(
            h.state
                .config
                .library_root
                .join(library::thumb_path(&hash))
                .exists(),
            "no thumbnail for the master"
        );

        // Every card is archived, like a frame's.
        let cards: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM master_headers WHERE master_id = ?")
            .bind(master_id)
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert!(cards >= 10, "only {cards} cards archived");
    }

    /// The failure this module exists to prevent: a signature that differs from
    /// the light's by one character matches nothing and reports no error.
    #[tokio::test]
    async fn the_signature_matches_the_one_the_frames_table_generates() {
        let h = Harness::new().await;
        h.write_frame_with("light/light_0.fits", &as_cards(&light_cards()), |_| 1600);
        let job = h.scan().await.unwrap();
        let p = h.await_job(job).await.unwrap();
        assert_eq!((p.imported, p.failed), (1, 0), "ingest failed: {p:?}");

        let outcome = import_file(&h, "master_dark.fits", &master_cards("Master Dark", "300.0"), &dark_request())
            .await
            .unwrap();
        let Outcome::Imported {
            master_id,
            warnings,
            ..
        } = outcome
        else {
            panic!("expected an import, got {outcome:?}");
        };

        let shared: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM frames f
               JOIN masters m ON m.calib_sig = f.calib_sig
              WHERE m.id = ?",
        )
        .bind(master_id)
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(shared, 1, "the master's signature matches no light");

        // And the warning that would have fired is absent, because it matched.
        assert!(
            !warnings.iter().any(|w| w.contains("no light in the library")),
            "{warnings:?}"
        );
    }

    /// The same check from the other side: a master nothing can use says so at
    /// import time rather than at 2 a.m.
    #[tokio::test]
    async fn a_master_no_light_can_use_warns_about_it() {
        let h = Harness::new().await;
        let outcome = import_file(&h, "master_bias.fits", &master_cards("Master Bias", "0.001"), &MasterImport::default())
            .await
            .unwrap();
        let Outcome::Imported {
            warnings,
            master_type,
            master_id,
        } = outcome
        else {
            panic!("expected an import, got {outcome:?}");
        };
        assert_eq!(master_type, MasterType::Bias);
        assert!(
            warnings.iter().any(|w| w.contains("no light in the library")),
            "{warnings:?}"
        );
        // A bias has no exposure worth storing.
        let exposure: Option<f64> = sqlx::query_scalar("SELECT exposure_s FROM masters WHERE id = ?")
            .bind(master_id)
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(exposure, None);
    }

    #[tokio::test]
    async fn a_master_with_no_camera_is_refused_rather_than_filed_under_unknown() {
        let h = Harness::new().await;
        let mut cards = master_cards("Master Dark", "300.0");
        cards.retain(|(k, _)| *k != "INSTRUME");
        let err = import_file(&h, "headless.fits", &cards, &dark_request())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("INSTRUME"), "{err}");
        assert_eq!(h.count("SELECT COUNT(*) FROM masters").await, 0);
    }

    #[tokio::test]
    async fn a_master_flat_is_refused_with_the_reason() {
        let h = Harness::new().await;
        let err = import_file(&h, "master_flat.fits", &master_cards("Master Flat", "3.0"), &MasterImport::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Flats are not kept"), "{err}");
        assert_eq!(h.count("SELECT COUNT(*) FROM masters").await, 0);
    }

    #[tokio::test]
    async fn a_dark_with_no_exposure_is_refused_unless_one_is_supplied() {
        let h = Harness::new().await;
        let mut cards = master_cards("Master Dark", "300.0");
        cards.retain(|(k, _)| *k != "EXPTIME");
        let err = import_file(&h, "a.fits", &cards, &dark_request())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("exposure"), "{err}");

        let ok = import_file(
            &h,
            "a.fits",
            &cards,
            &MasterImport {
                exposure_s: Some(300.0),
                ..dark_request()
            },
        )
        .await
        .unwrap();
        assert!(matches!(ok, Outcome::Imported { .. }), "{ok:?}");
    }

    #[tokio::test]
    async fn a_cooled_dark_with_no_temperature_says_it_fits_nothing() {
        let h = Harness::new().await;
        let mut cards = master_cards("Master Dark", "300.0");
        cards.retain(|(k, _)| *k != "CCD-TEMP");
        let Outcome::Imported { warnings, .. } = import_file(&h, "a.fits", &cards, &dark_request())
            .await
            .unwrap()
        else {
            panic!("expected an import");
        };
        assert!(
            warnings.iter().any(|w| w.contains("matched on temperature")),
            "{warnings:?}"
        );
    }

    #[tokio::test]
    async fn re_importing_the_same_bytes_is_recognised_rather_than_filed_twice() {
        let h = Harness::new().await;
        let path = h.write_frame_with(
            "master_dark.fits",
            &as_cards(&master_cards("Master Dark", "300.0")),
            |_| 600,
        );

        let first = import(&h.state, &path, "master_dark.fits", &dark_request())
            .await
            .unwrap();
        let Outcome::Imported { master_id, .. } = first else {
            panic!("expected an import, got {first:?}");
        };

        // Pointing at the same file again — the usual way this happens is a folder
        // imported twice — costs one hash and changes nothing.
        let again = import(&h.state, &path, "master_dark.fits", &dark_request())
            .await
            .unwrap();
        assert!(
            matches!(again, Outcome::Duplicate { master_id: id, .. } if id == master_id),
            "{again:?}"
        );
        assert_eq!(h.count("SELECT COUNT(*) FROM masters").await, 1);
    }

    #[tokio::test]
    async fn a_light_frame_is_not_accepted_as_a_master() {
        let h = Harness::new().await;
        let err = import_file(&h, "not_a_master.fits", &master_cards("Light Frame", "300.0"), &dark_request())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("light frame"), "{err}");
    }

    #[tokio::test]
    async fn an_archived_light_is_not_accepted_as_a_master_either() {
        let h = Harness::new().await;
        let path = h.write_frame_with("light.fits", &as_cards(&light_cards()), |_| 1600);
        h.scan().await.unwrap();
        let err = import(
            &h.state,
            &path,
            "light.fits",
            &MasterImport {
                master_type: Some(MasterType::Dark),
                ..Default::default()
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("already in the library as light frame"), "{err}");
    }

    /// The upload route carries these on the query string, so the wire format
    /// that matters is `serde_urlencoded` and not JSON.
    #[test]
    fn the_form_survives_the_query_string_it_arrives_on() {
        let req: MasterImport = serde_urlencoded::from_str(
            "master_type=dark&is_bias_subtracted=true&is_scalable=false\
             &name=dark+library&source_frame_count=40&set_temp_c=-10",
        )
        .unwrap();
        assert_eq!(req.master_type, Some(MasterType::Dark));
        assert!(req.is_bias_subtracted);
        assert!(!req.is_scalable);
        assert_eq!(req.name.as_deref(), Some("dark library"));
        assert_eq!(req.source_frame_count, Some(40));
        assert_eq!(req.set_temp_c, Some(-10.0));

        // Everything optional really is optional: an upload with nothing
        // asserted reads the type from the header and takes the safe defaults.
        let bare: MasterImport = serde_urlencoded::from_str("").unwrap();
        assert!(bare.master_type.is_none());
        assert!(!bare.is_bias_subtracted);
        assert!(!bare.is_scalable);

        // A flat is not a type the library keeps, so it does not parse at all.
        assert!(serde_urlencoded::from_str::<MasterImport>("master_type=flat").is_err());
    }

    #[test]
    fn scaling_requires_bias_subtraction_and_a_dark() {
        let req = MasterImport {
            is_scalable: true,
            ..Default::default()
        };
        let err = req.validate().unwrap_err().to_string();
        assert!(err.contains("pedestal"), "{err}");

        let ok = MasterImport {
            is_scalable: true,
            is_bias_subtracted: true,
            ..Default::default()
        };
        assert!(ok.validate().is_ok());

        let bias = MasterImport {
            master_type: Some(MasterType::Bias),
            ..ok
        };
        assert!(bias.validate().is_err());
    }

    #[test]
    fn the_detail_slug_names_exposure_and_temperature() {
        let meta = FrameMeta {
            bin_x: 1,
            bin_y: 1,
            ..Default::default()
        };
        assert_eq!(detail_slug(&meta, Some(300.0), Some(-10.0)), "300s_m10C_b1x1");
        assert_eq!(detail_slug(&meta, None, None), "b1x1");
    }
}
