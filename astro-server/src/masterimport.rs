//! Importing a master someone else built.
//!
//! Until now a row in `calibration_masters` could only come from [`stackjob`]:
//! the library matched raw calibration frames to lights, and stacking them here
//! was the only way to get a master. That leaves out the common case where the
//! master already exists — a `master_dark.fit` from Siril, WBPP's
//! `masterFlat_FILTER.xisf` exported to FITS, a dark library built years ago and
//! reused every season. Re-shooting those frames to get them into the library is
//! not a reasonable answer, and neither is stacking frames the user no longer
//! has.
//!
//! So this module is the other door into the same table. It takes a file the
//! user hands us, works out what it is, files it under `data/masters/` like any
//! built master, and writes the row. From that point nothing downstream can tell
//! the difference: the matcher, the calibrator and the UI all read
//! `calibration_masters` and neither know nor care which door a row came in
//! through. `built_by` records the provenance for the human.
//!
//! # What the user has to assert, and why
//!
//! Three things cannot be read from a FITS header and are therefore inputs:
//!
//!   * **the type** — `IMAGETYP` on a master is whatever the stacking tool felt
//!     like writing. `Master Dark`, `MASTER FLAT`, `Dark`, or nothing at all.
//!     [`role_from_image_type`] handles the spellings we have seen and the user
//!     overrides the rest.
//!   * **`is_bias_subtracted`** — the schema has said since 0001 that nothing in
//!     a header reliably records this. It decides whether the master may be
//!     scaled to another exposure, so guessing it wrong produces a plausible
//!     frame with the bias pedestal scaled along with the dark current.
//!   * **the session** — the whole point here. A master belongs to the run it
//!     was shot for, and no header records which run that was.
//!
//! # The failure this module works hardest to prevent
//!
//! A master whose `calib_sig` matches no light is not an error anywhere: the
//! matcher's `WHERE calib_sig = ?` simply returns nothing, calibration reports
//! "no master available", and the user is left with a file that visibly imported
//! and silently does nothing. A master stripped of `INSTRUME` is the usual
//! cause, `GAIN` the next — an unknown gain becomes `-1` in the signature, which
//! matches only other frames with an unknown gain.
//!
//! Two defences. A master with no camera in its header is *refused* rather than
//! filed under "Unknown camera", where it would match nothing forever. And every
//! import counts the lights that share its signature and says so, so a master
//! that will never be chosen says it at import time rather than at 2 a.m.

use std::path::Path;

use anyhow::{Context, Result, bail};
use astro_core::calibration::CalibSignature;
use astro_core::fits;
use astro_core::headers::{self, FrameMeta};
use astro_core::model::{CalibRole, FrameType};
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
    /// The session this master belongs to. Required since `0011`: calibration is
    /// session-owned, and a master with no session is matched to nothing at all,
    /// so accepting one would file a file that silently never calibrates
    /// anything — the exact failure this module works hardest to prevent.
    pub session_id: Option<i64>,
    /// Overrides `IMAGETYP`. Required when the header says nothing usable.
    pub master_type: Option<CalibRole>,
    pub name: Option<String>,
    pub notes: Option<String>,
    /// Whether the bias pedestal has already been removed. Only a
    /// bias-subtracted dark may be scaled to another exposure.
    #[serde(default)]
    pub is_bias_subtracted: bool,
    /// Allow the matcher to scale this dark to a different exposure. Refused
    /// unless `is_bias_subtracted`, because scaling a master that still holds
    /// its pedestal scales the pedestal too.
    #[serde(default)]
    pub is_scalable: bool,
    /// How many frames went into it. Unknown counts as a thin set by the
    /// matcher's reckoning, so it is worth supplying when the header lost it.
    pub source_frame_count: Option<i64>,
    /// Free text: `siril`, `pixinsight`, `wbpp`, `nina`. Defaults to `imported`.
    pub built_by: Option<String>,

    // ── Escape hatches for headers a stacking tool stripped ──────────────────
    /// Use this camera instead of resolving `INSTRUME`.
    pub camera_id: Option<i64>,
    /// Use this train instead of resolving `TELESCOP`. Flats and dark-flats only.
    pub optical_train_id: Option<i64>,
    /// Filter name, when `FILTER` is missing. Flats and dark-flats only.
    pub filter: Option<String>,
    /// Sensor gain, when `GAIN` is missing. Part of the calibration signature,
    /// so a wrong value here is a master that matches nothing.
    pub gain: Option<i64>,
    /// Sensor offset, when `OFFSET`/`BLKLEVEL` is missing.
    pub offset_adu: Option<i64>,
}

impl MasterImport {
    /// Reject what cannot work, before a CHECK constraint or a silent no-match
    /// does it in language nobody can act on.
    pub fn validate(&self) -> Result<()> {
        if self.session_id.is_none() {
            bail!(
                "a master has to belong to a session. Calibration is session-owned: the \
                 matcher only offers a master to the lights of its own session, so one \
                 filed without a session would never be chosen. Import it into the session \
                 you shot it for — to use it for another night as well, copy it into that \
                 session afterwards."
            );
        }
        if self.is_scalable && !self.is_bias_subtracted {
            bail!(
                "a master can only be scaled to another exposure once its bias pedestal has \
                 been removed — scaling one that still contains the pedestal scales the \
                 pedestal too, which looks like a slightly wrong dark rather than an error"
            );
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
        master_type: CalibRole,
        /// Things that will not stop the import but will stop the master being
        /// chosen. Shown verbatim.
        warnings: Vec<String>,
    },
    /// The same bytes are already in the library. If that master had no session
    /// and one was named here, it now has one.
    Duplicate {
        master_id: i64,
        master_type: CalibRole,
        attached_to_session: bool,
    },
}

/// Read the header, decode the pixels, and render the preview — one pass, off
/// the async runtime.
struct Decoded {
    meta: FrameMeta,
    width: usize,
    height: usize,
    bitpix: i64,
    file_size: i64,
    /// Mean of every sample, in whatever units the file is in.
    mean_level: f64,
    thumb: Option<Vec<u8>>,
    /// Frame count as the stacking tool recorded it, under any of its names.
    header_frame_count: Option<i64>,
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

    if let Some(id) = req.session_id {
        let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM sessions WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.db.read)
            .await?;
        if exists.is_none() {
            bail!("session {id} does not exist");
        }
    }

    // Hash before decoding. A re-import of a master already in the library is
    // the common case when a user points at their masters folder twice, and it
    // should cost one read rather than a full decode and a thumbnail.
    let hash = {
        let path = source.to_path_buf();
        tokio::task::spawn_blocking(move || library::hash_file(&path)).await??
    };

    if let Some(row) = sqlx::query(
        "SELECT id, master_type, session_id FROM calibration_masters WHERE content_hash = ?",
    )
    .bind(&hash)
    .fetch_optional(&state.db.read)
    .await?
    {
        let master_id: i64 = row.get(0);
        let master_type: String = row.get(1);
        let existing_session: Option<i64> = row.get(2);
        // Claiming a master that belongs to nobody is the useful half of a
        // duplicate. Re-pointing one that already names a session is not: it
        // would silently move a master out from under the run it was built for.
        let attach = req.session_id.is_some() && existing_session.is_none();
        if attach {
            sqlx::query("UPDATE calibration_masters SET session_id = ? WHERE id = ?")
                .bind(req.session_id)
                .bind(master_id)
                .execute(&state.db.write)
                .await?;
        }
        return Ok(Outcome::Duplicate {
            master_id,
            master_type: master_type.parse().unwrap_or(CalibRole::Dark),
            attached_to_session: attach,
        });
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

    let role = match req.master_type {
        Some(r) => r,
        // A light is *recognised* and refused, which is a different answer from
        // "unrecognised, tell me what this is" — dropping a light into the
        // master importer is a slip, not a gap in our header knowledge.
        None if meta.frame_type == Some(FrameType::Light) => bail!(
            "{filename} says it is a light frame, not a master. If it really is a master, \
             choose its type explicitly."
        ),
        None => meta
            .imagetyp_text
            .as_deref()
            .and_then(role_from_image_type)
            // `FrameMeta` already fell back to the path when IMAGETYP was
            // absent entirely, which catches `.../masters/flat/x.fits`.
            .or_else(|| meta.frame_type.and_then(role_of))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "cannot tell what kind of master {filename} is — its IMAGETYP is {}. \
                     Choose the type explicitly.",
                    match &meta.imagetyp_text {
                        Some(t) => format!("{t:?}"),
                        None => "missing".to_string(),
                    }
                )
            })?,
    };
    if req.is_scalable && role != CalibRole::Dark {
        bail!("only a master dark can be scaled to another exposure; this one is a {role}");
    }

    // ── Camera, train, filter ───────────────────────────────────────────────

    // A master with no camera would resolve to "Unknown camera", whose
    // `calib_sig` matches no real light — an import that works and a master that
    // is never chosen. Refusing here is the only point at which that is visible.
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
             belongs to. A master filed under the wrong camera is never matched to \
             anything and never reports an error — say which camera this is."
        ),
        None => resolve::get_or_create_camera(&state.db, meta).await?,
    };
    let camera = resolve::camera_info(&state.db.read, camera_id).await?;

    // Darks and bias are shot with the shutter closed: no train, no filter.
    // Recording either would be a false match waiting to happen.
    let wants_optics = matches!(role, CalibRole::Flat | CalibRole::DarkFlat);

    let (train_id, filter_id) = if wants_optics {
        let train = match req.optical_train_id {
            Some(id) => id,
            None => {
                if meta.telescope_text.is_none() {
                    warnings.push(
                        "no TELESCOP card, so this flat was filed under an unknown train; \
                         flats from a different train score a penalty"
                            .into(),
                    );
                }
                let telescope_id = resolve::get_or_create_telescope(&state.db, meta).await?;
                resolve::get_or_create_train(
                    &state.db,
                    telescope_id,
                    camera_id,
                    meta.focal_length_mm,
                )
                .await?
            }
        };
        let raw_filter = req.filter.as_deref().or(meta.filter_text.as_deref());
        if raw_filter.is_none() {
            warnings.push(
                "no FILTER card, so this flat is filed as unfiltered and will only match \
                 unfiltered lights"
                    .into(),
            );
        }
        (
            Some(train),
            Some(resolve::get_or_create_filter(&state.db, raw_filter).await?),
        )
    } else {
        (None, None)
    };

    // ── The signature ───────────────────────────────────────────────────────

    let gain = req.gain.or(meta.gain);
    let offset_adu = req.offset_adu.or(meta.offset_adu);
    if gain.is_none() {
        warnings.push(
            "no GAIN card: this master will only match lights whose gain is also unknown".into(),
        );
    }
    if offset_adu.is_none() {
        warnings.push(
            "no OFFSET card: this master will only match lights whose offset is also unknown"
                .into(),
        );
    }

    // Built by the same struct the matcher uses, whose `to_key` is contractually
    // identical to the `calib_sig` generated column on `frames`. A signature
    // formatted by hand here that differed by one character would make every
    // lookup silently return nothing.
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

    // The check that turns "imported fine, never used" into a sentence at import
    // time. Counting lights rather than all frames: a master exists to calibrate
    // lights, and matching darks would be no comfort.
    let matching_lights: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM frames
          WHERE frame_type = 'light' AND deleted_at IS NULL AND calib_sig = ?",
    )
    .bind(&calib_sig)
    .fetch_one(&state.db.read)
    .await?;
    if matching_lights == 0 {
        warnings.push(format!(
            "no light in the library shares this master's signature ({calib_sig}), so \
             nothing will be calibrated with it yet"
        ));
    }

    // ── Temperature, exposure, age ──────────────────────────────────────────

    // The matcher compares a master's `set_temp_c`. Most stacking tools keep
    // CCD-TEMP and drop SET-TEMP, and for a master the measured temperature is
    // the better answer anyway: it is what the frames were actually at.
    let set_temp_c = meta.set_temp_c.or(meta.ccd_temp_c);
    let obs_utc = meta.date_obs_utc.clone();
    if obs_utc.is_none() {
        warnings.push(
            "no DATE-OBS, so this master's age is measured from when it was imported \
             rather than when it was shot"
                .into(),
        );
    }

    let source_frame_count = req.source_frame_count.or(decoded.header_frame_count);
    if source_frame_count.is_none() {
        warnings.push(
            "the number of frames stacked into this master is unknown, so the matcher \
             scores it as a thin set"
                .into(),
        );
    }

    // A flat normalized to ~1.0 — which is what most tools write — would make the
    // matcher's full-well check read it as sitting at 0% of full well and dock it
    // 15 points forever. The column means "mean ADU of the input frames"; a
    // normalized flat simply does not carry that, so it records nothing rather
    // than something false.
    let mean_level_adu = match role {
        CalibRole::Flat if decoded.mean_level <= 2.0 => None,
        _ => Some(decoded.mean_level),
    };

    // ── The file, then the row ──────────────────────────────────────────────

    let scope = match (wants_optics, train_id) {
        (true, Some(id)) => format!("train-{id}"),
        _ => camera.name.clone(),
    };
    let relative = library::master_path(
        req.session_id,
        role,
        &scope,
        &detail_slug(meta, filter_id, set_temp_c),
        &hash,
    );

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

    let inserted = sqlx::query(
        "INSERT INTO calibration_masters
            (master_type, name, path, content_hash, file_size, camera_id,
             optical_train_id, filter_id, session_id, calib_sig,
             bin_x, bin_y, gain, offset_adu, readout_mode,
             width_px, height_px, exposure_s, set_temp_c, rotation_deg,
             mean_level_adu, is_bias_subtracted, is_scalable, source_frame_count,
             built_by, obs_start_utc, obs_end_utc, notes, bitpix,
             bayer_pattern, row_order, thumb_state)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                 ?, ?, ?, ?, ?, ?, ?, ?)
         RETURNING id",
    )
    .bind(role.as_str())
    .bind(&req.name)
    .bind(&relative)
    .bind(&hash)
    .bind(decoded.file_size)
    .bind(camera_id)
    .bind(train_id)
    .bind(filter_id)
    .bind(req.session_id)
    .bind(&calib_sig)
    .bind(meta.bin_x as i64)
    .bind(meta.bin_y as i64)
    .bind(gain)
    .bind(offset_adu)
    .bind(&meta.readout_mode)
    .bind(decoded.width as i64)
    .bind(decoded.height as i64)
    .bind(meta.exposure_s)
    .bind(set_temp_c)
    .bind(meta.rotation_deg)
    .bind(mean_level_adu)
    .bind(req.is_bias_subtracted as i64)
    .bind(req.is_scalable as i64)
    .bind(source_frame_count)
    .bind(built_by)
    .bind(&obs_utc)
    .bind(&obs_utc)
    .bind(&req.notes)
    .bind(decoded.bitpix)
    .bind(meta.bayer_pattern.map(|b| b.as_str()))
    .bind(meta.row_order.map(|r| r.as_str()))
    .bind(thumb_state)
    .fetch_one(&state.db.write)
    .await
    .context("recording the imported master")?;

    Ok(Outcome::Imported {
        master_id: inserted.get(0),
        master_type: role,
        warnings,
    })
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
    // The same refusal `MmapFrames::open` makes, for the same reason: calibration
    // is per-plane arithmetic, and an RGB master would quietly contribute its red
    // channel to every light it touched.
    if spec.planes != 1 {
        bail!(
            "{filename} has NAXIS3 = {}; a colour master cannot calibrate a mono or CFA \
             light. Export it as a single-plane FITS, or as three separate masters.",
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

    // A preview is a nicety, not a reason to refuse the import — a master flat's
    // dust motes are the thing you most want to see, but a master that renders
    // badly is still a perfectly good master.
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

    // Every spelling of "how many frames went into this" we have met.
    let header_frame_count = ["STACKCNT", "NCOMBINE", "NIMAGES", "NFRAMES", "NSTACK"]
        .iter()
        .find_map(|k| header.get_i64(k))
        .filter(|n| *n > 0);

    Ok(Decoded {
        meta,
        width: spec.width,
        height: spec.height,
        bitpix: spec.bitpix.code(),
        file_size: map.len() as i64,
        mean_level,
        thumb,
        header_frame_count,
    })
}

/// Recognise the `IMAGETYP` a stacking tool writes on a master.
///
/// Siril writes `Master Dark`, WBPP `MasterFlat`, some scripts just `DARK`. The
/// ordinary classifier handles the last; the first two only need the marker
/// stripped, which `normalize_image_type` has already reduced to a leading
/// `MASTER` token.
fn role_from_image_type(raw: &str) -> Option<CalibRole> {
    let norm = headers::normalize_image_type(raw);
    let norm = norm.strip_prefix("MASTER").unwrap_or(&norm).trim();
    match headers::classify_image_type(norm) {
        Ok(Some(ft)) => role_of(ft),
        _ => None,
    }
}

fn role_of(ft: FrameType) -> Option<CalibRole> {
    match ft {
        FrameType::Dark => Some(CalibRole::Dark),
        FrameType::Bias => Some(CalibRole::Bias),
        FrameType::Flat => Some(CalibRole::Flat),
        FrameType::DarkFlat => Some(CalibRole::DarkFlat),
        FrameType::Light => None,
    }
}

/// The filename's descriptive middle, mirroring the one `stackjob` builds so
/// imported and built masters sit side by side under the same naming.
// ── Copying a master into another session ────────────────────────────────────

/// What the copy form sends.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MasterCopy {
    /// The session that will own the copy.
    pub session_id: i64,
    /// Overrides the source's name. The notes default to the source's too.
    pub name: Option<String>,
    pub notes: Option<String>,
}

/// The result of a copy.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "outcome", rename_all = "lowercase")]
pub enum CopyOutcome {
    Copied {
        master_id: i64,
        path: String,
    },
    /// This master had already been copied into that session. The bytes are a
    /// pure function of the source and the target session, so re-copying is a
    /// no-op rather than a second quarter-gigabyte file.
    Duplicate {
        master_id: i64,
    },
}

/// Copy a master into another session, so that session can calibrate with it.
///
/// # Why a copy and not a second pointer
///
/// Calibration is session-owned: the matcher refuses a candidate from another
/// session outright, and reuse is meant to be an act rather than a coincidence of
/// matching signatures. That leaves the question of what "use last month's master
/// dark tonight" produces, and the answer is a real file inside tonight's session:
///
///   * `content_hash` stays the identity. Two rows sharing one file would make the
///     hash mean "these bytes exist somewhere" instead of "this master", and every
///     delete would need a refcount to know whether the file may go.
///   * Deleting or archiving a session can never reach into another one. What a
///     session owns is what is under its directory, with no exceptions and no
///     shared state.
///
/// The copy is not a byte-for-byte duplicate, and cannot be: the hash is UNIQUE.
/// [`fits::restamp_header`] adds three provenance cards — `SESSION`, `MSTRCOPY`
/// and `COPYHASH` — leaving the data unit untouched, so the pixels are identical,
/// every card the original carried survives, and the bytes differ exactly where
/// they should. Because the added cards are derived only from the source and the
/// target session, copying twice produces the same bytes and lands on the
/// `content_hash` conflict instead of a second file.
pub async fn copy_into_session(
    state: &AppState,
    master_id: i64,
    req: &MasterCopy,
) -> Result<CopyOutcome> {
    let row = sqlx::query(
        "SELECT m.id, m.master_type, m.name, m.path, m.content_hash, m.session_id,
                m.exposure_s, m.set_temp_c, m.bin_x, m.bin_y, m.filter_id,
                m.optical_train_id, m.is_retired, c.name AS camera_name
           FROM calibration_masters m
           JOIN cameras c ON c.id = m.camera_id
          WHERE m.id = ?",
    )
    .bind(master_id)
    .fetch_optional(&state.db.read)
    .await?
    .ok_or_else(|| anyhow::anyhow!("master {master_id} does not exist"))?;

    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM sessions WHERE id = ?")
        .bind(req.session_id)
        .fetch_optional(&state.db.read)
        .await?;
    if exists.is_none() {
        bail!("session {} does not exist", req.session_id);
    }
    if row.get::<Option<i64>, _>("session_id") == Some(req.session_id) {
        bail!(
            "master {master_id} already belongs to session {} — it needs no copy to be used there",
            req.session_id
        );
    }
    if row.get::<i64, _>("is_retired") == 1 {
        bail!(
            "master {master_id} is retired, so copying it would put a superseded master into \
             another session. Copy the master that replaced it."
        );
    }

    let role: CalibRole = row.get::<String, _>("master_type").parse()?;
    let source_hash: String = row.get("content_hash");
    let source_path: String = row.get("path");

    // Read, stamp and hash off the runtime, and under a CPU permit: this is a
    // few hundred megabytes of file IO plus a hash.
    let stamped = {
        let _permit = state.ingest.cpu_permit().await;
        let root = state.config.library_root.clone();
        let relative = source_path.clone();
        let hash_prefix = source_hash[..16.min(source_hash.len())].to_string();
        let target_session = req.session_id;
        tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, String)> {
            let bytes = std::fs::read(root.join(&relative))
                .with_context(|| format!("reading the master at {relative}"))?;
            let header = fits::parse_header(&bytes)
                .with_context(|| format!("parsing the header of {relative}"))?;
            let out = fits::restamp_header(
                &bytes,
                header.data_offset,
                &[
                    fits::OutCard::int("SESSION", target_session)
                        .with_comment("astro-manager session that owns this copy"),
                    fits::OutCard::int("MSTRCOPY", master_id)
                        .with_comment("copied from this master"),
                    fits::OutCard::str("COPYHASH", hash_prefix)
                        .with_comment("content hash of the master it came from"),
                ],
            )?;
            let hash = blake3::hash(&out).to_hex().to_string();
            Ok((out, hash))
        })
        .await??
    };
    let (bytes, hash) = stamped;

    // Copying the same master into the same session twice is idempotent, exactly
    // as re-stacking a group is.
    if let Some(existing) =
        sqlx::query_scalar::<_, i64>("SELECT id FROM calibration_masters WHERE content_hash = ?")
            .bind(&hash)
            .fetch_optional(&state.db.read)
            .await?
    {
        return Ok(CopyOutcome::Duplicate {
            master_id: existing,
        });
    }

    let scope = match (role, row.get::<Option<i64>, _>("optical_train_id")) {
        (CalibRole::Flat | CalibRole::DarkFlat, Some(id)) => format!("train-{id}"),
        _ => row.get::<String, _>("camera_name"),
    };
    let detail = {
        let mut parts: Vec<String> = Vec::new();
        if let Some(e) = row.get::<Option<f64>, _>("exposure_s").filter(|e| *e > 0.0) {
            parts.push(if e >= 1.0 {
                format!("{e:.0}s")
            } else {
                format!("{:.0}ms", e * 1000.0)
            });
        }
        if let Some(t) = row.get::<Option<f64>, _>("set_temp_c") {
            parts.push(format!("{t:.0}C"));
        }
        if let Some(f) = row.get::<Option<i64>, _>("filter_id") {
            parts.push(format!("f{f}"));
        }
        parts.push(format!(
            "b{}x{}",
            row.get::<i64, _>("bin_x"),
            row.get::<i64, _>("bin_y")
        ));
        parts.join("_")
    };

    // File first, then the row — the same order [`crate::stackjob`] argues for,
    // and for the same reason: only this call has these bytes, so there is no
    // hash to claim against a concurrent writer.
    let relative = library::master_path(Some(req.session_id), role, &scope, &detail, &hash);
    library::write_atomic(&state.config.library_root, &relative, &bytes)?;
    let relative = relative.to_string_lossy().to_string();

    // The preview is keyed by content hash, and the copy has a new one. Its pixels
    // are the source's, so the source's thumbnail is already correct — copy it
    // rather than decoding a quarter of a gigabyte to redraw the same image.
    let thumb_state = {
        let root = &state.config.library_root;
        let from = root.join(library::thumb_path(&source_hash));
        match std::fs::read(&from) {
            Ok(jpeg) => {
                library::write_atomic(root, &library::thumb_path(&hash), &jpeg)?;
                "ok"
            }
            Err(_) => "skipped",
        }
    };

    // INSERT … SELECT rather than forty binds: everything descriptive is the
    // source's by definition, and listing it twice is how a column added later
    // gets silently dropped from copies.
    //
    // `source_group_id` is deliberately NULL — the group it was built from belongs
    // to another session — and `stack_job_id` is not carried either, since no job
    // here built anything. `copied_from_master_id` is the provenance that replaces
    // both.
    let inserted = sqlx::query(
        "INSERT INTO calibration_masters
            (master_type, name, path, content_hash, file_size, camera_id,
             optical_train_id, filter_id, session_id, panel_id, source_group_id,
             calib_sig, bin_x, bin_y, gain, offset_adu, readout_mode,
             width_px, height_px, exposure_s, set_temp_c, rotation_deg,
             mean_level_adu, is_bias_subtracted, is_scalable, source_frame_count,
             built_by, obs_start_utc, obs_end_utc, valid_from, valid_until, notes,
             bitpix, bayer_pattern, row_order, rejected_sample_count,
             stack_params_json, stacker_version, thumb_state, copied_from_master_id)
         SELECT master_type, COALESCE(?, name), ?, ?, ?, camera_id,
                optical_train_id, filter_id, ?, panel_id, NULL,
                calib_sig, bin_x, bin_y, gain, offset_adu, readout_mode,
                width_px, height_px, exposure_s, set_temp_c, rotation_deg,
                mean_level_adu, is_bias_subtracted, is_scalable, source_frame_count,
                built_by, obs_start_utc, obs_end_utc, valid_from, valid_until,
                COALESCE(?, notes),
                bitpix, bayer_pattern, row_order, rejected_sample_count,
                stack_params_json, stacker_version, ?, id
           FROM calibration_masters WHERE id = ?
         RETURNING id",
    )
    .bind(req.name.as_deref().filter(|s| !s.trim().is_empty()))
    .bind(&relative)
    .bind(&hash)
    .bind(bytes.len() as i64)
    .bind(req.session_id)
    .bind(req.notes.as_deref().filter(|s| !s.trim().is_empty()))
    .bind(thumb_state)
    .bind(master_id)
    .fetch_one(&state.db.write)
    .await?;

    let new_id: i64 = inserted.get(0);
    tracing::info!(
        source = master_id,
        master_id = new_id,
        session_id = req.session_id,
        "copied a master into another session"
    );
    Ok(CopyOutcome::Copied {
        master_id: new_id,
        path: relative,
    })
}

fn detail_slug(meta: &FrameMeta, filter_id: Option<i64>, set_temp_c: Option<f64>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(e) = meta.exposure_s {
        if e > 0.0 {
            parts.push(if e >= 1.0 {
                format!("{e:.0}s")
            } else {
                format!("{:.0}ms", e * 1000.0)
            });
        }
    }
    if let Some(t) = set_temp_c {
        parts.push(format!("{t:.0}C"));
    }
    if let Some(f) = filter_id {
        parts.push(format!("f{f}"));
    }
    parts.push(format!("b{}x{}", meta.bin_x, meta.bin_y));
    parts.join("_")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::tests::{Harness, as_cards};

    /// The cards a master carries once a stacking tool has written it: the
    /// signature-bearing ones survive, `IMAGETYP` names the master, and there is
    /// no session anywhere in sight.
    fn master_cards(kind: &str, exposure: &str, filter: &str) -> Vec<(&'static str, String)> {
        vec![
            ("IMAGETYP", format!("'{kind}'")),
            ("DATE-OBS", "'2026-07-25T20:00:00.000'".to_string()),
            ("EXPTIME", exposure.to_string()),
            ("GAIN", "100".to_string()),
            ("OFFSET", "30".to_string()),
            ("XBINNING", "1".to_string()),
            ("YBINNING", "1".to_string()),
            ("CCD-TEMP", "-10.0".to_string()),
            ("FILTER", format!("'{filter}'")),
            ("INSTRUME", "'ZWO ASI2600MM Pro'".to_string()),
            ("TELESCOP", "'Esprit 100'".to_string()),
            ("FOCALLEN", "550.0".to_string()),
            ("STACKCNT", "40".to_string()),
        ]
    }

    /// A light that shares the fixture master's calibration signature exactly —
    /// same camera, binning, gain, offset and dimensions — so the only thing
    /// standing between it and the master is which session each belongs to.
    fn light_cards(date: &str, exposure: &str) -> Vec<(&'static str, String)> {
        let mut cards = master_cards("Light Frame", exposure, "Ha");
        for (key, value) in cards.iter_mut() {
            if *key == "DATE-OBS" {
                *value = format!("'{date}'");
            }
        }
        cards.retain(|(k, _)| *k != "STACKCNT");
        // A cooled camera's darks are matched on the setpoint, so the light has to
        // carry one; the master's was derived from its CCD-TEMP at import.
        cards.push(("SET-TEMP", "-10.0".to_string()));
        cards.push(("OBJECT", "'M 31'".to_string()));
        cards
    }

    async fn a_session(h: &Harness) -> i64 {
        sqlx::query_scalar("INSERT INTO sessions (name) VALUES ('test') RETURNING id")
            .fetch_one(&h.state.db.write)
            .await
            .unwrap()
    }

    fn dark_request(session_id: i64) -> MasterImport {
        MasterImport {
            session_id: Some(session_id),
            is_bias_subtracted: true,
            is_scalable: true,
            built_by: Some("siril".into()),
            ..Default::default()
        }
    }

    /// The whole reuse story in one test: a master owned by one session becomes
    /// usable by another only as a copy, and the copy is a real, independent file
    /// with the same pixels, its own hash and its provenance recorded both in the
    /// row and in the FITS header.
    #[tokio::test]
    async fn copying_a_master_gives_the_other_session_its_own_file() {
        let h = Harness::new().await;
        let owner = a_session(&h).await;
        let borrower = a_session(&h).await;
        let path = h.write_frame_with(
            "master_dark.fits",
            &as_cards(&master_cards("Master Dark", "300.0", "None")),
            |_| 600,
        );
        let Outcome::Imported { master_id, .. } =
            import(&h.state, &path, "master_dark.fits", &dark_request(owner))
                .await
                .unwrap()
        else {
            panic!("the fixture master failed to import");
        };

        let copied = copy_into_session(
            &h.state,
            master_id,
            &MasterCopy {
                session_id: borrower,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let CopyOutcome::Copied {
            master_id: copy_id,
            path: copy_path,
        } = copied
        else {
            panic!("expected a copy, got {copied:?}");
        };

        // Owned by the borrower, filed under it, and pointing back at the source.
        let row = sqlx::query(
            "SELECT session_id, copied_from_master_id, content_hash, source_group_id,
                    is_bias_subtracted, is_scalable, built_by, calib_sig, source_frame_count
               FROM calibration_masters WHERE id = ?",
        )
        .bind(copy_id)
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(row.get::<Option<i64>, _>(0), Some(borrower));
        assert_eq!(row.get::<Option<i64>, _>(1), Some(master_id));
        assert_eq!(row.get::<Option<i64>, _>(3), None, "the group is not ours");
        // Everything that decides how it may be used comes across unchanged.
        assert_eq!(row.get::<i64, _>(4), 1);
        assert_eq!(row.get::<i64, _>(5), 1);
        assert_eq!(row.get::<String, _>(6), "siril");
        assert_eq!(row.get::<Option<i64>, _>(8), Some(40));
        let source_sig: String =
            sqlx::query_scalar("SELECT calib_sig FROM calibration_masters WHERE id = ?")
                .bind(master_id)
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        assert_eq!(
            row.get::<String, _>(7),
            source_sig,
            "a copy that lost its signature would match nothing"
        );
        assert!(
            copy_path.starts_with(&format!("data/sessions/{borrower}/masters/dark/")),
            "filed at {copy_path}"
        );

        // Same pixels, different bytes, and the header says where it came from.
        let (source_path, source_hash): (String, String) =
            sqlx::query_as("SELECT path, content_hash FROM calibration_masters WHERE id = ?")
                .bind(master_id)
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        assert_ne!(row.get::<String, _>(2), source_hash);
        let root = &h.state.config.library_root;
        let (original, _) = crate::frameset::load_frame(root, &source_path).unwrap();
        let (copy, header) = crate::frameset::load_frame(root, &copy_path).unwrap();
        assert_eq!(original.data, copy.data, "the pixels were re-encoded");
        assert_eq!(header.get_i64("SESSION"), Some(borrower));
        assert_eq!(header.get_i64("MSTRCOPY"), Some(master_id));
        assert_eq!(
            header.get_i64("STACKCNT"),
            Some(40),
            "a source card was lost"
        );

        // Copying again is a no-op rather than a second quarter-gigabyte file.
        let again = copy_into_session(
            &h.state,
            master_id,
            &MasterCopy {
                session_id: borrower,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(
            matches!(again, CopyOutcome::Duplicate { master_id: id } if id == copy_id),
            "{again:?}"
        );

        // And the two obvious mistakes are refused in language that says what to do.
        let into_itself = copy_into_session(
            &h.state,
            master_id,
            &MasterCopy {
                session_id: owner,
                ..Default::default()
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(into_itself.contains("already belongs"), "{into_itself}");
    }

    /// End to end, the thing the copy exists for: a night whose own dark set was
    /// never shot borrows another night's master, and its lights calibrate — but
    /// only after the copy, never before it.
    #[tokio::test]
    async fn a_copy_is_what_makes_another_session_calibrate() {
        let h = Harness::new().await;
        let owner = a_session(&h).await;
        let master = h.write_frame_with(
            "master_dark.fits",
            &as_cards(&master_cards("Master Dark", "300.0", "None")),
            |_| 600,
        );
        let Outcome::Imported { master_id, .. } =
            import(&h.state, &master, "master_dark.fits", &dark_request(owner))
                .await
                .unwrap()
        else {
            panic!("the fixture master failed to import");
        };

        // A light in its own session, matching the master's signature exactly.
        h.write_frame_with(
            "light.fits",
            &as_cards(&light_cards("2026-08-20T22:00:00.000", "300.0")),
            |_| 1600,
        );
        h.scan().await.unwrap();
        let borrower: i64 =
            sqlx::query_scalar("SELECT session_id FROM frames WHERE frame_type = 'light' LIMIT 1")
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        assert_ne!(borrower, owner);

        let dark_assignments = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM calibration_assignments WHERE role = 'dark'",
            )
            .fetch_one(&h.state.db.read)
            .await
            .unwrap()
        };

        crate::matcher::run(&h.state.db, None).await.unwrap();
        assert_eq!(
            dark_assignments().await,
            0,
            "another session's master must not be chosen"
        );

        copy_into_session(
            &h.state,
            master_id,
            &MasterCopy {
                session_id: borrower,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        crate::matcher::run(&h.state.db, None).await.unwrap();

        let chosen: Option<i64> =
            sqlx::query_scalar("SELECT master_id FROM calibration_assignments WHERE role = 'dark'")
                .fetch_optional(&h.state.db.read)
                .await
                .unwrap()
                .flatten();
        let chosen = chosen.expect("the copy should now calibrate this session's light");
        assert_ne!(chosen, master_id, "it must be the copy, not the original");
        assert_eq!(
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT copied_from_master_id FROM calibration_masters WHERE id = ?"
            )
            .bind(chosen)
            .fetch_one(&h.state.db.read)
            .await
            .unwrap(),
            Some(master_id)
        );
    }

    #[tokio::test]
    async fn a_master_dark_is_filed_and_recorded() {
        let h = Harness::new().await;
        let session = a_session(&h).await;
        let path = h.write_frame_with(
            "master_dark.fits",
            &as_cards(&master_cards("Master Dark", "300.0", "None")),
            |_| 600,
        );

        let outcome = import(&h.state, &path, "master_dark.fits", &dark_request(session))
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
        assert_eq!(master_type, CalibRole::Dark);

        let row = sqlx::query(
            "SELECT path, master_type, session_id, is_bias_subtracted, is_scalable,
                    source_frame_count, built_by, exposure_s, set_temp_c, thumb_state,
                    content_hash, mean_level_adu
             FROM calibration_masters WHERE id = ?",
        )
        .bind(master_id)
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();

        let relative: String = row.get(0);
        assert!(
            relative.starts_with(&format!("data/sessions/{session}/masters/dark/")),
            "an imported master is filed inside the session that owns it, not at {relative}"
        );
        assert_eq!(row.get::<String, _>(1), "dark");
        assert_eq!(row.get::<Option<i64>, _>(2), Some(session));
        assert_eq!(row.get::<i64, _>(3), 1);
        assert_eq!(row.get::<i64, _>(4), 1);
        // Read from STACKCNT, not asserted by the user.
        assert_eq!(row.get::<Option<i64>, _>(5), Some(40));
        assert_eq!(row.get::<String, _>(6), "siril");
        assert_eq!(row.get::<Option<f64>, _>(7), Some(300.0));
        // No SET-TEMP in the header, so CCD-TEMP stands in.
        assert_eq!(row.get::<Option<f64>, _>(8), Some(-10.0));
        assert_eq!(row.get::<f64, _>(11), 600.0);

        // The file is really there, and the original is untouched.
        assert!(h.state.config.library_root.join(&relative).exists());
        assert!(path.exists(), "the user's own copy was moved or deleted");

        // A master gets a preview like a frame does, keyed by the same hash, so
        // `/api/thumb/:hash` serves it with no special case.
        assert_eq!(row.get::<String, _>(9), "ok");
        let hash: String = row.get(10);
        assert!(
            h.state
                .config
                .library_root
                .join(library::thumb_path(&hash))
                .exists(),
            "no thumbnail for the master"
        );
    }

    /// The failure this module exists to prevent: a signature that differs from
    /// the light's by one character matches nothing and reports no error.
    #[tokio::test]
    async fn the_signature_matches_the_one_the_frames_table_generates() {
        let h = Harness::new().await;
        let session = a_session(&h).await;

        let mut light = master_cards("Light Frame", "300.0", "Ha");
        light.push(("OBJECT", "'M 31'".to_string()));
        h.write_frame_with("light/light_0.fits", &as_cards(&light), |_| 1600);
        let job = h.scan().await.unwrap();
        let p = h.await_job(job).await.unwrap();
        assert_eq!((p.imported, p.failed), (1, 0), "ingest failed: {p:?}");

        let path = h.write_frame_with(
            "master_dark.fits",
            &as_cards(&master_cards("Master Dark", "300.0", "None")),
            |_| 600,
        );
        let outcome = import(&h.state, &path, "master_dark.fits", &dark_request(session))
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
               JOIN calibration_masters m ON m.calib_sig = f.calib_sig
              WHERE m.id = ? AND f.frame_type = 'light'",
        )
        .bind(master_id)
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(shared, 1, "the master's signature matches no light");

        // And the warning that would have fired is absent, because it matched.
        assert!(
            !warnings
                .iter()
                .any(|w| w.contains("shares this master's signature")),
            "{warnings:?}"
        );
    }

    /// The same check from the other side: a master nothing can use says so at
    /// import time rather than at 2 a.m.
    #[tokio::test]
    async fn a_master_no_light_can_use_warns_about_it() {
        let h = Harness::new().await;
        let session = a_session(&h).await;
        let path = h.write_frame_with(
            "master_bias.fits",
            &as_cards(&master_cards("Master Bias", "0.001", "None")),
            |_| 500,
        );
        let outcome = import(
            &h.state,
            &path,
            "master_bias.fits",
            &MasterImport {
                session_id: Some(session),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let Outcome::Imported {
            warnings,
            master_type,
            ..
        } = outcome
        else {
            panic!("expected an import, got {outcome:?}");
        };
        assert_eq!(master_type, CalibRole::Bias);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("no light in the library")),
            "{warnings:?}"
        );
    }

    #[tokio::test]
    async fn a_master_with_no_camera_is_refused_rather_than_filed_under_unknown() {
        let h = Harness::new().await;
        let session = a_session(&h).await;
        let mut cards = master_cards("Master Dark", "300.0", "None");
        cards.retain(|(k, _)| *k != "INSTRUME");
        let path = h.write_frame_with("headless.fits", &as_cards(&cards), |_| 600);

        let err = import(&h.state, &path, "headless.fits", &dark_request(session))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("INSTRUME"), "{err}");

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM calibration_masters")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn re_importing_the_same_bytes_is_recognised_rather_than_filed_twice() {
        let h = Harness::new().await;
        let path = h.write_frame_with(
            "master_dark.fits",
            &as_cards(&master_cards("Master Dark", "300.0", "None")),
            |_| 600,
        );

        let session = a_session(&h).await;
        let first = import(&h.state, &path, "master_dark.fits", &dark_request(session))
            .await
            .unwrap();
        let Outcome::Imported { master_id, .. } = first else {
            panic!("expected an import, got {first:?}");
        };

        // Pointing at the same file again — the usual way this happens is a folder
        // imported twice — costs one hash and changes nothing.
        let again = import(&h.state, &path, "master_dark.fits", &dark_request(session))
            .await
            .unwrap();
        assert!(
            matches!(again, Outcome::Duplicate { master_id: id, .. } if id == master_id),
            "{again:?}"
        );
        assert_eq!(
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT session_id FROM calibration_masters WHERE id = ?"
            )
            .bind(master_id)
            .fetch_one(&h.state.db.read)
            .await
            .unwrap(),
            Some(session)
        );

        // A third import naming a *different* session leaves it where it is: a
        // master already claimed is not silently moved out from under its run.
        let other = a_session(&h).await;
        let third = import(&h.state, &path, "master_dark.fits", &dark_request(other))
            .await
            .unwrap();
        assert!(
            matches!(
                third,
                Outcome::Duplicate {
                    attached_to_session: false,
                    ..
                }
            ),
            "{third:?}"
        );
        assert_eq!(
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT session_id FROM calibration_masters WHERE id = ?"
            )
            .bind(master_id)
            .fetch_one(&h.state.db.read)
            .await
            .unwrap(),
            Some(session)
        );

        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM calibration_masters")
                .fetch_one(&h.state.db.read)
                .await
                .unwrap(),
            1
        );
    }

    /// A normalized flat sits at ~1 ADU. Recording that as the mean level would
    /// have the matcher read it as 0% of full well and dock it 15 points for
    /// ever, so it records nothing instead.
    #[tokio::test]
    async fn a_normalized_flat_records_no_mean_level() {
        let h = Harness::new().await;
        let session = a_session(&h).await;
        let path = h.write_frame_with(
            "master_flat.fits",
            &as_cards(&master_cards("Master Flat", "3.0", "Ha")),
            |_| 1,
        );
        let outcome = import(
            &h.state,
            &path,
            "master_flat.fits",
            &MasterImport {
                session_id: Some(session),
                ..Default::default()
            },
        )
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
        assert_eq!(master_type, CalibRole::Flat);

        let row = sqlx::query(
            "SELECT mean_level_adu, optical_train_id, filter_id
             FROM calibration_masters WHERE id = ?",
        )
        .bind(master_id)
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(row.get::<Option<f64>, _>(0), None);
        // A flat is the one master that carries optics.
        assert!(row.get::<Option<i64>, _>(1).is_some(), "flat has no train");
        assert!(row.get::<Option<i64>, _>(2).is_some(), "flat has no filter");
    }

    /// Attaching a master to a session must not change what may be added to it
    /// afterwards.
    ///
    /// The master import resolves — and where necessary creates — a camera, a
    /// telescope, an optical train and a filter, which are the same rows the
    /// ingest resolves for a frame. `session_mismatch` reads trains from
    /// `frames`, so a master cannot make a light disagree with its session; this
    /// test is what keeps that true.
    #[tokio::test]
    async fn lights_can_still_be_added_after_a_master_flat() {
        let h = Harness::new().await;
        let session = a_session(&h).await;

        let master = h.write_frame_with(
            "master_flat.fits",
            &as_cards(&master_cards("Master Flat", "3.0", "Ha")),
            |_| 20000,
        );
        import(
            &h.state,
            &master,
            "master_flat.fits",
            &MasterImport {
                session_id: Some(session),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        // Out of the way, so the scan below sees only the light.
        std::fs::remove_file(&master).unwrap();

        let mut light = master_cards("Light Frame", "300.0", "Ha");
        light.push(("OBJECT", "'M 31'".to_string()));
        h.write_frame_with("light/light_0.fits", &as_cards(&light), |_| 1600);

        let job = h
            .scan_with(
                h.source.clone(),
                false,
                crate::ingest::ImportOverrides {
                    session_id: Some(session),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let p = h.await_job(job).await.unwrap();
        assert_eq!(
            (p.imported, p.failed, p.held, p.skipped),
            (1, 0, 0, 0),
            "a master flat blocked the lights that follow it: {p:?}"
        );
    }

    #[tokio::test]
    async fn a_light_frame_is_not_accepted_as_a_master() {
        let h = Harness::new().await;
        let session = a_session(&h).await;
        let path = h.write_frame_with(
            "not_a_master.fits",
            &as_cards(&master_cards("Light Frame", "300.0", "Ha")),
            |_| 1600,
        );
        let err = import(&h.state, &path, "not_a_master.fits", &dark_request(session))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("light frame"), "{err}");
    }

    /// The upload route carries these on the query string, so the wire format
    /// that matters is `serde_urlencoded` and not JSON — a `CalibRole` that only
    /// round-tripped through JSON would 400 every upload.
    #[test]
    fn the_form_survives_the_query_string_it_arrives_on() {
        let req: MasterImport = serde_urlencoded::from_str(
            "session_id=7&master_type=darkflat&is_bias_subtracted=true&is_scalable=false\
             &name=dark+library&source_frame_count=40",
        )
        .unwrap();
        assert_eq!(req.session_id, Some(7));
        assert_eq!(req.master_type, Some(CalibRole::DarkFlat));
        assert!(req.is_bias_subtracted);
        assert!(!req.is_scalable);
        assert_eq!(req.name.as_deref(), Some("dark library"));
        assert_eq!(req.source_frame_count, Some(40));

        // Everything optional really is optional: an upload with nothing
        // asserted reads the type from the header and takes the safe defaults.
        let bare: MasterImport = serde_urlencoded::from_str("").unwrap();
        assert!(bare.master_type.is_none());
        assert!(!bare.is_bias_subtracted);
        assert!(!bare.is_scalable);
    }

    #[test]
    fn the_master_marker_is_stripped_before_classifying() {
        assert_eq!(role_from_image_type("Master Dark"), Some(CalibRole::Dark));
        assert_eq!(role_from_image_type("MASTERFLAT"), Some(CalibRole::Flat));
        assert_eq!(
            role_from_image_type("master_dark_flat"),
            Some(CalibRole::DarkFlat)
        );
        assert_eq!(role_from_image_type("Bias Frame"), Some(CalibRole::Bias));
    }

    #[test]
    fn a_light_is_not_a_role() {
        // Not "unrecognised": recognised, and refused. The caller turns this
        // into "that is a light frame" rather than "choose a type".
        assert_eq!(role_from_image_type("Master Light"), None);
        assert_eq!(role_from_image_type("Light Frame"), None);
    }

    #[test]
    fn an_unrecognised_type_asks_rather_than_guesses() {
        assert_eq!(role_from_image_type("integration"), None);
        assert_eq!(role_from_image_type(""), None);
    }

    #[test]
    fn scaling_requires_bias_subtraction() {
        let req = MasterImport {
            session_id: Some(1),
            is_scalable: true,
            ..Default::default()
        };
        let err = req.validate().unwrap_err().to_string();
        assert!(err.contains("pedestal"), "{err}");

        let ok = MasterImport {
            session_id: Some(1),
            is_scalable: true,
            is_bias_subtracted: true,
            ..Default::default()
        };
        assert!(ok.validate().is_ok());
    }

    /// A master with no session is matched to nothing, so it is refused at the
    /// door rather than filed as a file that silently never calibrates anything.
    #[test]
    fn an_import_without_a_session_is_refused() {
        let err = MasterImport::default().validate().unwrap_err().to_string();
        assert!(err.contains("belong to a session"), "{err}");
    }

    #[test]
    fn the_detail_slug_matches_the_shape_stackjob_builds() {
        let meta = FrameMeta {
            exposure_s: Some(300.0),
            bin_x: 1,
            bin_y: 1,
            ..Default::default()
        };
        assert_eq!(detail_slug(&meta, None, Some(-10.0)), "300s_-10C_b1x1");

        let flat = FrameMeta {
            exposure_s: Some(0.25),
            bin_x: 2,
            bin_y: 2,
            ..Default::default()
        };
        assert_eq!(detail_slug(&flat, Some(3), None), "250ms_f3_b2x2");
    }
}
