//! Turning a FITS header into the fields the library actually stores.
//!
//! Almost every datum here lives under several different keywords depending on
//! who wrote the file, and several of them are actively misleading. This module
//! is where that knowledge is written down: each field has a priority chain, the
//! keyword that won is recorded, and anything derived from an untrustworthy
//! source drags [`FrameMeta::confidence`] down until the frame lands in the
//! review queue.
//!
//! The single most consequential rule in this file: **`EGAIN` is never mapped to
//! gain.** It is electrons-per-ADU (a float around 0.25), not the camera's gain
//! setting, and conflating them silently puts every light in the wrong bucket
//! when the library looks for a master that fits.
//!
//! It also decides what the library keeps at all — see [`archive_decision`]:
//! calibrated lights are archived, and everything a folder scan sweeps up along
//! with them (raw darks, flats, masters, stacks) is turned away with a reason.

use crate::fits::{Header, parse_f64, parse_i64};
use crate::model::{BayerPattern, CoordSource, FrameType, RowOrder, TempSource};

/// Everything we extract from one frame's header.
///
/// Optional fields are genuinely optional — a great many real files omit
/// `SET-TEMP`, `OFFSET` or any pointing information at all, and the pipeline has
/// to cope rather than reject.
#[derive(Debug, Clone, Default)]
pub struct FrameMeta {
    pub frame_type: Option<FrameType>,
    /// `IMAGETYP` names a master (`Master Dark`, `MASTERFLAT`): `frame_type` is
    /// then the kind of master, not what the file is.
    pub is_master: bool,
    /// Set when `IMAGETYP` names something we deliberately refuse to import
    /// (focus runs, alignment exposures, live-stack previews).
    pub skip_reason: Option<&'static str>,
    /// How many frames were integrated into this file, when a stacking tool
    /// said so. Absent for a single sub.
    pub stack_count: Option<i64>,
    /// Image planes: 1 for mono or CFA data, 3 for a debayered colour image.
    pub color_planes: u32,
    /// What the header says about having been calibrated.
    pub calibration: CalibrationEvidence,

    pub date_obs_utc: Option<String>,
    pub exposure_s: Option<f64>,
    pub gain: Option<i64>,
    pub offset_adu: Option<i64>,
    pub readout_mode: Option<String>,
    pub bin_x: u32,
    pub bin_y: u32,
    pub width_px: Option<u32>,
    pub height_px: Option<u32>,
    pub bitpix: Option<i64>,
    pub set_temp_c: Option<f64>,
    pub ccd_temp_c: Option<f64>,
    pub temp_source: TempSource,

    /// Origin of a cropped readout within the full sensor, when the writer
    /// records it. Without this a subframe cannot be matched against full-frame
    /// calibration, because we would not know where to crop the master.
    pub roi_x: Option<u32>,
    pub roi_y: Option<u32>,

    pub ra_j2000_deg: Option<f64>,
    pub dec_j2000_deg: Option<f64>,
    pub coord_source: CoordSource,
    pub rotation_deg: Option<f64>,
    /// Plate scale from a WCS solution, when one is present. More trustworthy
    /// than anything derived from `FOCALLEN`.
    pub wcs_scale_asec: Option<f64>,
    pub airmass: Option<f64>,
    pub altitude_deg: Option<f64>,
    pub azimuth_deg: Option<f64>,

    pub focal_length_mm: Option<f64>,
    pub pixel_size_um: Option<f64>,
    pub bayer_pattern: Option<BayerPattern>,
    pub row_order: Option<RowOrder>,

    pub site_lat_deg: Option<f64>,
    pub site_lon_deg: Option<f64>,

    pub software: Option<String>,
    pub telescope_text: Option<String>,
    pub instrument_text: Option<String>,
    pub object_text: Option<String>,
    pub imagetyp_text: Option<String>,
    pub filter_text: Option<String>,

    /// 0..=1. Starts at 1.0 and is reduced by each low-trust resolution.
    pub confidence: f64,
    /// Human-readable notes about what was guessed, surfaced in the review queue.
    pub warnings: Vec<String>,
}

impl FrameMeta {
    fn warn(&mut self, penalty: f64, message: impl Into<String>) {
        self.confidence = (self.confidence - penalty).max(0.0);
        self.warnings.push(message.into());
    }

    /// Frames below this threshold are flagged for user review on import.
    pub const REVIEW_THRESHOLD: f64 = 0.75;

    pub fn needs_review(&self) -> bool {
        self.confidence < Self::REVIEW_THRESHOLD
    }
}

/// Confidence deducted when a frame carries no usable observation time.
///
/// Exposed so the caller can give it back when the user supplies the date
/// explicitly: queueing a frame for review to ask about something they have
/// already told us is just noise.
pub const MISSING_DATE_PENALTY: f64 = 0.5;

/// Extract every mapped field from a parsed header.
///
/// `path_hint` is the file's path; it is only consulted when `IMAGETYP` is
/// missing entirely, which happens with DSLR conversions and some SharpCap
/// captures. Directory names like `.../Darks/` are a weak but real signal.
pub fn extract(header: &Header, path_hint: Option<&str>) -> FrameMeta {
    let mut m = FrameMeta {
        confidence: 1.0,
        bin_x: 1,
        bin_y: 1,
        color_planes: 1,
        temp_source: TempSource::None,
        coord_source: CoordSource::None,
        ..Default::default()
    };

    m.software = text(header, &["SWCREATE", "CREATOR", "PROGRAM", "SWOWNER"]);

    extract_frame_type(header, path_hint, &mut m);
    m.stack_count = ["STACKCNT", "NCOMBINE", "NIMAGES", "NFRAMES", "NSTACK"]
        .iter()
        .find_map(|k| header.get_i64(k))
        .filter(|n| *n > 0);
    m.calibration = calibration_evidence(header, path_hint);
    extract_geometry(header, &mut m);
    extract_exposure(header, &mut m);
    extract_temperature(header, &mut m);
    extract_time(header, &mut m);
    extract_optics(header, &mut m);
    extract_pointing(header, &mut m);
    extract_site(header, &mut m);

    m.telescope_text = text(header, &["TELESCOP", "SCOPE", "OTA"]);
    m.instrument_text = text(header, &["INSTRUME", "CAMERA", "DETNAM"]);
    m.object_text = text(header, &["OBJECT", "OBJNAME", "TARGET", "OBJCTID"]);
    m.filter_text = text(header, &["FILTER", "FILTNAME", "FILTER1"]);

    m
}

// ── Frame type ───────────────────────────────────────────────────────────────

/// `IMAGETYP` values that mean "this is not a science frame". Ekos writes focus
/// and alignment exposures into the capture directory under some configurations;
/// importing them as lights quietly poisons every integration total.
const SKIPPED_IMAGE_TYPES: &[(&str, &str)] = &[
    ("FOCUS", "autofocus exposure"),
    ("AUTOFOCUS", "autofocus exposure"),
    ("ALIGN", "plate-solve alignment exposure"),
    ("SNAPSHOT", "preview snapshot"),
    ("PREVIEW", "preview snapshot"),
    ("GUIDE", "guider exposure"),
    ("LIVESTACK", "live-stack output"),
    ("STACKED", "stacked output, not a sub"),
];

/// Normalize an `IMAGETYP`-ish string for comparison: uppercase, punctuation to
/// spaces, whitespace collapsed, and a trailing "FRAME"/"FIELD" removed so
/// `Light Frame`, `LIGHT` and `light` all agree.
pub fn normalize_image_type(raw: &str) -> String {
    let upper: String = raw
        .to_ascii_uppercase()
        .chars()
        .map(|c| if c == '-' || c == '_' { ' ' } else { c })
        .collect();
    let mut parts: Vec<&str> = upper.split_whitespace().collect();
    while matches!(parts.last().copied(), Some("FRAME") | Some("FIELD")) {
        parts.pop();
    }
    parts.join(" ")
}

/// Map a normalized `IMAGETYP` to a frame type, or to a skip reason.
pub fn classify_image_type(normalized: &str) -> Result<Option<FrameType>, &'static str> {
    for (needle, reason) in SKIPPED_IMAGE_TYPES {
        if normalized == *needle {
            return Err(reason);
        }
    }
    // Dark-flat must be tested before both "DARK" and "FLAT", since it contains
    // neither as a whole-string match but would match a naive contains() check.
    let ft = match normalized {
        "DARKFLAT" | "DARK FLAT" | "FLATDARK" | "FLAT DARK" => Some(FrameType::DarkFlat),
        "LIGHT" | "SCIENCE" | "TARGET" | "OBJECT" => Some(FrameType::Light),
        "DARK" => Some(FrameType::Dark),
        "FLAT" => Some(FrameType::Flat),
        // MaxIm DL writes 'Zero' for bias; some writers use 'Offset'.
        "BIAS" | "ZERO" | "OFFSET" => Some(FrameType::Bias),
        _ => None,
    };
    Ok(ft)
}

/// Weak fallback: infer the type from a directory name in the path.
fn classify_from_path(path: &str) -> Option<FrameType> {
    // Walk from the deepest component outward: `.../M31/Ha/Light/x.fits` should
    // resolve as a light even though `M31` appears earlier.
    for segment in path.split(['/', '\\']).rev() {
        let norm = normalize_image_type(segment);
        let ft = match norm.as_str() {
            "LIGHTS" | "LIGHT" => Some(FrameType::Light),
            "DARKS" | "DARK" => Some(FrameType::Dark),
            "FLATS" | "FLAT" => Some(FrameType::Flat),
            "BIAS" | "BIASES" | "OFFSETS" | "OFFSET" | "ZERO" => Some(FrameType::Bias),
            "DARKFLATS" | "DARK FLATS" | "DARKFLAT" | "DARK FLAT" => Some(FrameType::DarkFlat),
            _ => None,
        };
        if ft.is_some() {
            return ft;
        }
    }
    None
}

/// Recognise the `IMAGETYP` a stacking tool writes on a master and return the
/// kind of master it is.
///
/// Siril writes `Master Dark`, WBPP `MasterFlat`, some scripts just `DARK`. The
/// marker only needs stripping: `normalize_image_type` has already reduced it to
/// a leading `MASTER` token, and the ordinary classifier does the rest. Returns
/// `None` when there is no marker, or when what follows it names nothing.
pub fn master_type_from_image_type(raw: &str) -> Option<FrameType> {
    let norm = normalize_image_type(raw);
    let rest = norm.strip_prefix("MASTER")?.trim();
    match classify_image_type(rest) {
        Ok(Some(ft)) if ft != FrameType::Light => Some(ft),
        _ => None,
    }
}

fn extract_frame_type(header: &Header, path_hint: Option<&str>, m: &mut FrameMeta) {
    // ASIAIR writes FRAME rather than IMAGETYP.
    m.imagetyp_text = text(header, &["IMAGETYP", "FRAME", "IMGTYPE", "FRAMETYP"]);

    if let Some(raw) = m.imagetyp_text.clone() {
        if let Some(ft) = master_type_from_image_type(&raw) {
            m.frame_type = Some(ft);
            m.is_master = true;
            return;
        }
        let norm = normalize_image_type(&raw);
        match classify_image_type(&norm) {
            Err(reason) => {
                m.skip_reason = Some(reason);
                return;
            }
            Ok(Some(ft)) => {
                m.frame_type = Some(ft);
                return;
            }
            Ok(None) => {
                m.warn(0.3, format!("unrecognised IMAGETYP {raw:?}"));
            }
        }
    }

    if let Some(path) = path_hint {
        if let Some(ft) = classify_from_path(path) {
            m.frame_type = Some(ft);
            m.warn(
                0.3,
                format!("frame type {ft} inferred from the directory name, not the header"),
            );
            return;
        }
    }

    m.warn(0.6, "no IMAGETYP and no usable path hint; type is a guess");
}

// ── What gets archived ───────────────────────────────────────────────────────

/// Whether a file belongs in the library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveDecision {
    /// A light: archive it.
    Light,
    /// Anything else, with a sentence for the import log.
    Skip(String),
}

/// Decide whether a file is a light to archive, or something to turn away.
///
/// The library keeps calibrated lights and nothing else; masters have their own
/// door. A folder of calibrated output routinely holds more than the lights —
/// the raw darks next to them, the masters Siril built, an integration — and
/// each is refused with the reason, rather than filed as a light or dropped
/// without a word.
///
/// A file whose header names no type at all is archived as a light. It has
/// already lost confidence for the missing `IMAGETYP`, so it lands in the review
/// queue; refusing it outright would make a DSLR conversion impossible to keep.
/// The order matters: a master's `IMAGETYP` is otherwise unrecognised, and an
/// unrecognised type falls through to "light".
pub fn archive_decision(m: &FrameMeta) -> ArchiveDecision {
    if let Some(reason) = m.skip_reason {
        return ArchiveDecision::Skip(reason.to_string());
    }
    match (m.is_master, m.frame_type) {
        (true, Some(FrameType::Dark | FrameType::Bias)) => {
            let ft = m.frame_type.unwrap();
            return ArchiveDecision::Skip(format!(
                "master {ft}: masters are not lights — import it on the Masters page"
            ));
        }
        (true, Some(ft)) => {
            return ArchiveDecision::Skip(format!(
                "master {ft}: flats are not kept, since they only fit the night they were shot"
            ));
        }
        (false, Some(ft @ (FrameType::Dark | FrameType::Bias))) => {
            return ArchiveDecision::Skip(format!(
                "raw {ft} frame: calibration frames are not archived — build a master and import it on the Masters page"
            ));
        }
        (false, Some(ft @ (FrameType::Flat | FrameType::DarkFlat))) => {
            return ArchiveDecision::Skip(format!(
                "raw {ft} frame: flats are applied when calibrating, before the lights are imported, and are not kept"
            ));
        }
        _ => {}
    }
    if let Some(n) = m.stack_count.filter(|n| *n > 1) {
        return ArchiveDecision::Skip(format!(
            "an integration of {n} frames, not a single sub"
        ));
    }
    if !matches!(m.color_planes, 1 | 3) {
        return ArchiveDecision::Skip(format!(
            "an image cube of {} planes, not a mono or colour light",
            m.color_planes
        ));
    }
    ArchiveDecision::Light
}

// ── Calibration evidence ─────────────────────────────────────────────────────

/// What a header says about the frame having been calibrated.
///
/// There is no reliable "this was calibrated" card: MaxIm writes `CALSTAT`,
/// PixInsight `PEDESTAL` and `HISTORY` lines, Siril its own `HISTORY` and a
/// `pp_` filename prefix. So this collects every hint and only one conclusion
/// is drawn from it — [`CalibrationEvidence::looks_raw`], which is a warning on
/// import and never a refusal.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CalibrationEvidence {
    /// Samples are floating point. Every calibrating tool writes floats by
    /// default; capture software writes integers.
    pub float_samples: bool,
    /// Human-readable hints that the frame was calibrated, beyond the sample
    /// type.
    pub signals: Vec<String>,
    /// The tool that calibrated it, when the header gives it away.
    pub calibrated_by: Option<&'static str>,
}

impl CalibrationEvidence {
    /// Integer samples and not a single sign of calibration: most likely a raw
    /// light imported by mistake.
    pub fn looks_raw(&self) -> bool {
        !self.float_samples && self.signals.is_empty()
    }
}

/// `HISTORY`/`COMMENT` text that only a calibration step writes.
const CALIBRATION_HISTORY_WORDS: &[&str] = &[
    "CALIBRAT",
    "IMAGECALIBRATION",
    "PREPROCESS",
    "MASTER DARK",
    "MASTER BIAS",
    "MASTER FLAT",
    "MASTER-DARK",
    "MASTER-FLAT",
    "MASTERDARK",
    "MASTERFLAT",
];

pub fn calibration_evidence(header: &Header, path_hint: Option<&str>) -> CalibrationEvidence {
    let mut ev = CalibrationEvidence {
        float_samples: header.get_i64("BITPIX").is_some_and(|b| b < 0),
        ..Default::default()
    };

    if let Some(v) = header.get("CALSTAT") {
        ev.signals.push(format!("CALSTAT = '{v}'"));
        ev.calibrated_by.get_or_insert("maxim");
    }
    if header.contains("PEDESTAL") {
        ev.signals.push("PEDESTAL card".to_string());
    }

    let mut history_hit = false;
    for card in &header.cards {
        if !matches!(card.keyword.as_str(), "HISTORY" | "COMMENT") {
            continue;
        }
        let Some(text) = card.comment.as_deref() else {
            continue;
        };
        let upper = text.to_ascii_uppercase();
        if upper.contains("PIXINSIGHT") || upper.contains("IMAGECALIBRATION") {
            ev.calibrated_by = Some("pixinsight");
        } else if upper.contains("SIRIL") {
            ev.calibrated_by.get_or_insert("siril");
        }
        if !history_hit && CALIBRATION_HISTORY_WORDS.iter().any(|w| upper.contains(w)) {
            history_hit = true;
            ev.signals.push(format!("{}: {text}", card.keyword));
        }
    }

    // Every program card, not just the first: capture software's SWCREATE
    // usually survives into the calibrated file next to the calibrator's own.
    for k in ["SWCREATE", "CREATOR", "PROGRAM", "SWOWNER", "SOFTWARE"] {
        let Some(v) = header.get(k) else { continue };
        let upper = v.to_ascii_uppercase();
        if upper.contains("SIRIL") {
            ev.calibrated_by.get_or_insert("siril");
            ev.signals.push(format!("{k} = '{v}'"));
        } else if upper.contains("PIXINSIGHT") {
            ev.calibrated_by = Some("pixinsight");
            ev.signals.push(format!("{k} = '{v}'"));
        }
    }

    // Siril prefixes the output of its preprocessing step with `pp_`.
    if let Some(name) = path_hint.and_then(|p| p.rsplit(['/', '\\']).next()) {
        if name.to_ascii_lowercase().starts_with("pp_") {
            ev.signals.push("pp_ filename prefix".to_string());
            ev.calibrated_by.get_or_insert("siril");
        }
    }

    ev
}

// ── Geometry, binning, ROI ───────────────────────────────────────────────────

fn extract_geometry(header: &Header, m: &mut FrameMeta) {
    m.width_px = header.get_i64("NAXIS1").map(|v| v as u32);
    m.height_px = header.get_i64("NAXIS2").map(|v| v as u32);
    m.bitpix = header.get_i64("BITPIX");
    m.color_planes = match header.get_i64("NAXIS") {
        Some(3) => header.get_i64("NAXIS3").unwrap_or(1).max(1) as u32,
        _ => 1,
    };

    let (bx, by) = binning(header);
    m.bin_x = bx;
    m.bin_y = by;

    m.roi_x = header
        .get_i64("XORGSUBF")
        .or_else(|| header.get_i64("FRAMEX"))
        .or_else(|| header.get_i64("SUBFRAMX"))
        .map(|v| v.max(0) as u32);
    m.roi_y = header
        .get_i64("YORGSUBF")
        .or_else(|| header.get_i64("FRAMEY"))
        .or_else(|| header.get_i64("SUBFRAMY"))
        .map(|v| v.max(0) as u32);

    m.row_order = header.get("ROWORDER").and_then(|v| {
        match v.trim().to_ascii_uppercase().replace('_', "-").as_str() {
            "BOTTOM-UP" => Some(RowOrder::BottomUp),
            "TOP-DOWN" => Some(RowOrder::TopDown),
            _ => None,
        }
    });

    m.bayer_pattern = header
        .get_any(&["BAYERPAT", "COLORTYP"])
        .and_then(|(_, v)| v.parse().ok());
}

/// Binning, from whichever of the three conventions the writer used.
pub fn binning(header: &Header) -> (u32, u32) {
    let x = header
        .get_i64("XBINNING")
        .or_else(|| header.get_i64("CCDXBIN"))
        .or_else(|| header.get_i64("BINX"));
    let y = header
        .get_i64("YBINNING")
        .or_else(|| header.get_i64("CCDYBIN"))
        .or_else(|| header.get_i64("BINY"));

    if let (Some(x), Some(y)) = (x, y) {
        return (x.clamp(1, 16) as u32, y.clamp(1, 16) as u32);
    }

    // Some software writes a single `BINNING` card, either `2` or `'2x2'`.
    if let Some(raw) = header.get("BINNING") {
        let t = raw.trim().to_ascii_lowercase();
        if let Some((a, b)) = t.split_once('x') {
            if let (Some(a), Some(b)) = (parse_i64(a), parse_i64(b)) {
                return (a.clamp(1, 16) as u32, b.clamp(1, 16) as u32);
            }
        }
        if let Some(v) = parse_i64(&t) {
            let v = v.clamp(1, 16) as u32;
            return (v, v);
        }
    }

    let x = x.unwrap_or(1).clamp(1, 16) as u32;
    let y = y.unwrap_or(x as i64).clamp(1, 16) as u32;
    (x, y)
}

// ── Exposure, gain, offset ───────────────────────────────────────────────────

fn extract_exposure(header: &Header, m: &mut FrameMeta) {
    // Ekos writes both EXPTIME and EXPOSURE and they can disagree (one rounded).
    // EXPTIME is the standard keyword, so it wins.
    m.exposure_s = number(header, &["EXPTIME", "EXPOSURE", "EXPTIMEN", "ITIME"]);

    // GAIN only. EGAIN is electrons/ADU and mapping it here would be a disaster:
    // every frame would get gain 0 or 1 and the calibration signature would
    // collapse different acquisition settings into one bucket.
    m.gain = number(header, &["GAIN", "CCDGAIN", "ISOSPEED"]).map(|v| v.round() as i64);

    // ZWO/ASIAIR historically wrote BLKLEVEL; older ZWO wrote BRIGHTNS.
    m.offset_adu =
        number(header, &["OFFSET", "BLKLEVEL", "BLKLEVEL1", "BRIGHTNS"]).map(|v| v.round() as i64);

    // Readout mode changes read noise and amp-glow structure, so it is part of
    // the calibration signature rather than decoration.
    m.readout_mode = text(header, &["READOUTM", "READMODE", "GAINMODE"]);

    if m.gain.is_none() && header.contains("EGAIN") {
        m.warn(
            0.1,
            "no GAIN card (EGAIN is present but is electrons/ADU, not the gain setting)",
        );
    }
}

// ── Temperature ──────────────────────────────────────────────────────────────

fn extract_temperature(header: &Header, m: &mut FrameMeta) {
    m.ccd_temp_c = number(header, &["CCD-TEMP", "CCDTEMP", "SENSORTEMP", "TEMPERAT"]);

    if let Some(set) = number(header, &["SET-TEMP", "SETTEMP", "CCDSETP"]) {
        m.set_temp_c = Some(set);
        m.temp_source = TempSource::Set;
    } else {
        // Left as None deliberately. Deriving a pseudo-setpoint from CCD-TEMP is
        // possible but weakens the dark-matching guarantee, so it is an explicit
        // opt-in performed later by the resolver, not a silent default here.
        m.temp_source = TempSource::None;
    }
}

// ── Time ─────────────────────────────────────────────────────────────────────

fn extract_time(header: &Header, m: &mut FrameMeta) {
    // DATE-OBS is the exposure START in UTC. DATE is the file-write time and
    // must never be used as an observation time — it can be days later if the
    // file was reprocessed.
    let raw = header.get_any(&["DATE-OBS", "DATE_OBS", "DATEOBS"]);

    match raw {
        Some((_, v)) => {
            m.date_obs_utc = normalize_timestamp(v);
            if m.date_obs_utc.is_none() {
                m.warn(0.4, format!("unparseable DATE-OBS {v:?}"));
            }
            // A DATE-LOC that equals DATE-OBS means the writer put local time in
            // DATE-OBS. N.I.N.A. writes both correctly; older tools did not.
            if let Some(loc) = header.get("DATE-LOC") {
                if normalize_timestamp(loc) == m.date_obs_utc && m.date_obs_utc.is_some() {
                    m.warn(
                        0.2,
                        "DATE-OBS equals DATE-LOC; the timestamp may be local time, not UTC",
                    );
                }
            }
        }
        None => {
            m.warn(
                MISSING_DATE_PENALTY,
                "no DATE-OBS; session assignment will be unreliable",
            );
        }
    }
}

/// Coerce a FITS timestamp into `YYYY-MM-DDTHH:MM:SS[.fff]Z`.
///
/// Stored as text because that form sorts lexicographically in SQLite and stays
/// readable when inspecting the database by hand.
pub fn normalize_timestamp(raw: &str) -> Option<String> {
    let t = raw.trim().trim_end_matches('Z');
    if t.len() < 10 {
        return None;
    }
    let (date, time) = match t.split_once('T') {
        Some((d, tm)) => (d, tm),
        None => (t, "00:00:00"),
    };

    let mut dparts = date.split('-');
    let y: i32 = dparts.next()?.parse().ok()?;
    let mo: u32 = dparts.next()?.parse().ok()?;
    let d: u32 = dparts.next()?.parse().ok()?;
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }

    let mut tparts = time.split(':');
    let h: u32 = tparts.next()?.trim().parse().ok()?;
    let mi: u32 = tparts.next().unwrap_or("0").trim().parse().ok()?;
    let sec_raw = tparts.next().unwrap_or("0").trim();
    let secs: f64 = parse_f64(sec_raw)?;
    if h > 23 || mi > 59 || !(0.0..61.0).contains(&secs) {
        return None;
    }

    let whole = secs.trunc() as u32;
    let millis = ((secs - secs.trunc()) * 1000.0).round() as u32;
    Some(format!(
        "{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{whole:02}.{millis:03}Z"
    ))
}

// ── Optics ───────────────────────────────────────────────────────────────────

fn extract_optics(header: &Header, m: &mut FrameMeta) {
    m.focal_length_mm = number(header, &["FOCALLEN", "FOCALLENGTH"]).filter(|v| *v > 0.0);

    // XPIXSZ is ambiguous: some writers report the physical pixel size, others
    // the effective size after binning. We store what was written and let the
    // resolver disambiguate against the known camera, which is the only place
    // the physical size is actually known.
    m.pixel_size_um = number(header, &["XPIXSZ", "PIXSIZE1", "PIXSZ", "PIXELSIZE"])
        .filter(|v| *v > 0.0 && *v < 100.0);
}

// ── Pointing ─────────────────────────────────────────────────────────────────

fn extract_pointing(header: &Header, m: &mut FrameMeta) {
    m.airmass = number(header, &["AIRMASS", "SECZ"]);
    m.altitude_deg = number(header, &["OBJCTALT", "ALTITUDE", "ALT-OBJ"]);
    m.azimuth_deg = number(header, &["OBJCTAZ", "AZIMUTH", "AZ-OBJ"]);

    // A plate solve is the only pointing source precise enough to cluster mosaic
    // panels by, so it takes absolute priority.
    let solved = header
        .get("CTYPE1")
        .map(|c| c.trim().to_ascii_uppercase().starts_with("RA---"))
        .unwrap_or(false);

    if solved {
        if let (Some(ra), Some(dec)) = (header.get_f64("CRVAL1"), header.get_f64("CRVAL2")) {
            m.ra_j2000_deg = Some(normalize_ra(ra));
            m.dec_j2000_deg = Some(dec.clamp(-90.0, 90.0));
            m.coord_source = CoordSource::Wcs;
            let (scale, rot) = wcs_scale_and_rotation(header);
            m.wcs_scale_asec = scale;
            m.rotation_deg = rot;
        }
    }

    if m.coord_source == CoordSource::None {
        // Decimal RA/DEC cards. N.I.N.A. and Ekos write degrees here, but a few
        // writers put RA in hours; cross-check against OBJCTRA when available.
        if let (Some(ra), Some(dec)) = (
            number(header, &["RA", "RA_OBJ", "OBJCTRA_D"]),
            number(header, &["DEC", "DEC_OBJ", "OBJCTDEC_D"]),
        ) {
            let ra_deg = disambiguate_ra_units(header, ra, m);
            m.ra_j2000_deg = Some(normalize_ra(ra_deg));
            m.dec_j2000_deg = Some(dec.clamp(-90.0, 90.0));
            m.coord_source = CoordSource::RaDec;
        }
    }

    if m.coord_source == CoordSource::None {
        // Sexagesimal strings. RA is in HOURS here, Dec in degrees.
        let ra = header
            .get_any(&["OBJCTRA", "RA-OBJ"])
            .and_then(|(_, v)| parse_sexagesimal(v));
        let dec = header
            .get_any(&["OBJCTDEC", "DEC-OBJ"])
            .and_then(|(_, v)| parse_sexagesimal(v));
        if let (Some(ra_h), Some(dec_d)) = (ra, dec) {
            m.ra_j2000_deg = Some(normalize_ra(ra_h * 15.0));
            m.dec_j2000_deg = Some(dec_d.clamp(-90.0, 90.0));
            m.coord_source = CoordSource::Objct;
        }
    }

    if m.rotation_deg.is_none() {
        m.rotation_deg = number(header, &["ROTATANG", "OBJCTROT", "ROTATOR", "POSANGLE"]);
    }
}

/// Decide whether a bare `RA` card holds degrees or hours.
///
/// A value ≤ 24 is ambiguous on its own. When `OBJCTRA` (unambiguously hours) is
/// also present, comparing the two settles it; otherwise we assume degrees,
/// which is what the overwhelming majority of writers mean, and warn.
fn disambiguate_ra_units(header: &Header, ra: f64, m: &mut FrameMeta) -> f64 {
    if ra > 24.0 {
        return ra;
    }
    if let Some(hours) = header
        .get_any(&["OBJCTRA", "RA-OBJ"])
        .and_then(|(_, v)| parse_sexagesimal(v))
    {
        if (hours - ra).abs() < 0.05 {
            return ra * 15.0;
        }
        if (hours * 15.0 - ra).abs() < 0.5 {
            return ra;
        }
    }
    m.warn(
        0.1,
        format!("RA={ra} is ambiguous (hours or degrees); assuming degrees"),
    );
    ra
}

/// Wrap a right ascension into `[0, 360)`.
pub fn normalize_ra(ra: f64) -> f64 {
    let r = ra % 360.0;
    if r < 0.0 { r + 360.0 } else { r }
}

/// Plate scale and field rotation from the WCS transformation matrix.
///
/// Accepts both the `CDi_j` form and the older `CDELTi` + `CROTA2` form.
pub fn wcs_scale_and_rotation(header: &Header) -> (Option<f64>, Option<f64>) {
    let cd11 = header.get_f64("CD1_1");
    let cd12 = header.get_f64("CD1_2");
    let cd21 = header.get_f64("CD2_1");
    let cd22 = header.get_f64("CD2_2");

    if let (Some(a), Some(b), Some(c), Some(d)) = (cd11, cd12, cd21, cd22) {
        // Scale is the geometric mean of the matrix' column norms; using the
        // determinant instead would go to zero for a mirrored solution.
        let sx = (a * a + c * c).sqrt();
        let sy = (b * b + d * d).sqrt();
        let scale = ((sx * sy).sqrt() * 3600.0).abs();
        let rot = b.atan2(d).to_degrees();
        let rot = if rot < 0.0 { rot + 360.0 } else { rot };
        return (
            (scale.is_finite() && scale > 0.0).then_some(scale),
            Some(rot),
        );
    }

    let cdelt = header
        .get_f64("CDELT2")
        .or_else(|| header.get_f64("CDELT1"))
        .map(|v| (v * 3600.0).abs())
        .filter(|v| *v > 0.0);
    let crota = header.get_f64("CROTA2").or_else(|| header.get_f64("CROTA1"));
    (cdelt, crota)
}

/// Parse `+41 16 09`, `41:16:09.5`, `-00 12 30` or a bare decimal.
///
/// The sign belongs to the whole value, not just the leading field — `-00 12 30`
/// is a small *negative* declination, and treating the minutes as positive
/// because the degrees field is `-0` is a classic off-by-a-sign bug.
pub fn parse_sexagesimal(raw: &str) -> Option<f64> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }

    let negative = t.starts_with('-');
    let body = t.trim_start_matches(['+', '-']).trim();

    let parts: Vec<&str> = body
        .split(|c: char| c == ':' || c == ' ' || c == 'h' || c == 'm' || c == 'd' || c == '\'')
        .filter(|s| !s.is_empty())
        .collect();

    if parts.is_empty() {
        return None;
    }
    if parts.len() == 1 {
        let v = parse_f64(parts[0])?;
        return Some(if negative { -v } else { v });
    }

    let d = parse_f64(parts[0])?.abs();
    let m = parts.get(1).and_then(|s| parse_f64(s)).unwrap_or(0.0);
    let s = parts
        .get(2)
        .and_then(|s| parse_f64(s.trim_end_matches(['"', 's'])))
        .unwrap_or(0.0);

    if !(0.0..60.0).contains(&m) || !(0.0..61.0).contains(&s) {
        return None;
    }

    let value = d + m / 60.0 + s / 3600.0;
    Some(if negative { -value } else { value })
}

// ── Site ─────────────────────────────────────────────────────────────────────

fn extract_site(header: &Header, m: &mut FrameMeta) {
    // Ekos writes these reliably, which makes automatic site detection viable
    // for anyone who images from more than one location.
    m.site_lat_deg = header
        .get_any(&["SITELAT", "LAT-OBS", "OBSGEO-B", "LATITUDE"])
        .and_then(|(_, v)| parse_sexagesimal(v))
        .filter(|v| (-90.0..=90.0).contains(v));
    m.site_lon_deg = header
        .get_any(&["SITELONG", "LONG-OBS", "OBSGEO-L", "LONGITUD"])
        .and_then(|(_, v)| parse_sexagesimal(v))
        .filter(|v| (-180.0..=180.0).contains(v));
}

// ── Small helpers ────────────────────────────────────────────────────────────

fn text(header: &Header, keywords: &[&str]) -> Option<String> {
    header.get_any(keywords).and_then(|(_, v)| {
        let t = v.trim();
        // Placeholder values that are worse than nothing: they look like data
        // but carry none, and would create bogus equipment/target rows.
        let junk = t.is_empty()
            || t.eq_ignore_ascii_case("none")
            || t.eq_ignore_ascii_case("unknown")
            || t.eq_ignore_ascii_case("n/a");
        (!junk).then(|| t.to_string())
    })
}

fn number(header: &Header, keywords: &[&str]) -> Option<f64> {
    header
        .get_any(keywords)
        .and_then(|(_, v)| parse_f64(v))
        .filter(|v| v.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fits::{build_header_blocks, parse_header};

    fn meta(extra: &[(&str, &str)]) -> FrameMeta {
        meta_with_path(extra, None)
    }

    fn meta_with_path(extra: &[(&str, &str)], path: Option<&str>) -> FrameMeta {
        // A test overriding one of the structural cards replaces it rather than
        // adding a second copy, which the index would ignore.
        let mut cards: Vec<(&str, &str)> = [
            ("SIMPLE", "T"),
            ("BITPIX", "16"),
            ("NAXIS", "2"),
            ("NAXIS1", "6248"),
            ("NAXIS2", "4176"),
        ]
        .into_iter()
        .filter(|(k, _)| !extra.iter().any(|(e, _)| e == k))
        .collect();
        cards.extend_from_slice(extra);
        let bytes = build_header_blocks(&cards);
        let h = parse_header(&bytes).unwrap();
        extract(&h, path)
    }

    // ── The EGAIN trap ───────────────────────────────────────────────────────

    #[test]
    fn egain_is_never_mistaken_for_gain() {
        // A header with only EGAIN must leave gain unset rather than reporting
        // 0. If this regresses, every frame collapses into one calibration
        // bucket and darks get matched across completely different settings.
        let m = meta(&[("EGAIN", "0.2513"), ("EXPTIME", "300.0")]);
        assert_eq!(m.gain, None);
        assert!(m.warnings.iter().any(|w| w.contains("EGAIN")));
    }

    #[test]
    fn gain_wins_when_both_are_present() {
        let m = meta(&[("EGAIN", "0.2513"), ("GAIN", "100")]);
        assert_eq!(m.gain, Some(100));
    }

    // ── Offset variants ──────────────────────────────────────────────────────

    #[test]
    fn asiair_blklevel_maps_to_offset() {
        let m = meta(&[("BLKLEVEL", "30")]);
        assert_eq!(m.offset_adu, Some(30));
    }

    #[test]
    fn explicit_offset_beats_blklevel() {
        let m = meta(&[("BLKLEVEL", "30"), ("OFFSET", "50")]);
        assert_eq!(m.offset_adu, Some(50));
    }

    // ── Exposure ─────────────────────────────────────────────────────────────

    #[test]
    fn exptime_beats_exposure_when_they_disagree() {
        let m = meta(&[("EXPTIME", "300.0"), ("EXPOSURE", "300")]);
        assert_eq!(m.exposure_s, Some(300.0));
        let m = meta(&[("EXPOSURE", "59.998")]);
        assert_eq!(m.exposure_s, Some(59.998));
    }

    // ── Timestamps ───────────────────────────────────────────────────────────

    #[test]
    fn date_card_is_never_used_as_observation_time() {
        // DATE is the file-write time. A frame with only DATE must end up with
        // no observation timestamp, not a wrong one.
        let m = meta(&[("DATE", "'2026-07-26T18:00:00'")]);
        assert_eq!(m.date_obs_utc, None);
        assert!(m.confidence < 1.0);
    }

    #[test]
    fn date_obs_is_normalized_to_millisecond_utc() {
        let m = meta(&[("DATE-OBS", "'2026-07-25T22:14:03.25'")]);
        assert_eq!(m.date_obs_utc.as_deref(), Some("2026-07-25T22:14:03.250Z"));
    }

    #[test]
    fn date_obs_without_a_time_defaults_to_midnight() {
        assert_eq!(
            normalize_timestamp("2026-07-25").as_deref(),
            Some("2026-07-25T00:00:00.000Z")
        );
    }

    #[test]
    fn nonsense_timestamps_are_rejected_not_coerced() {
        assert_eq!(normalize_timestamp("not a date"), None);
        assert_eq!(normalize_timestamp("2026-13-01T00:00:00"), None);
        assert_eq!(normalize_timestamp("2026-07-25T25:00:00"), None);
    }

    #[test]
    fn date_obs_matching_date_loc_is_flagged_as_possibly_local() {
        let m = meta(&[
            ("DATE-OBS", "'2026-07-25T22:14:03'"),
            ("DATE-LOC", "'2026-07-25T22:14:03'"),
        ]);
        assert!(m.warnings.iter().any(|w| w.contains("local time")));
    }

    // ── IMAGETYP ─────────────────────────────────────────────────────────────

    #[test]
    fn imagetyp_variants_all_normalize() {
        for raw in ["Light Frame", "LIGHT", "light", "Light_Frame", "Science"] {
            let norm = normalize_image_type(raw);
            assert_eq!(
                classify_image_type(&norm),
                Ok(Some(FrameType::Light)),
                "failed on {raw:?}"
            );
        }
        for raw in ["Bias Frame", "BIAS", "Zero", "Offset"] {
            let norm = normalize_image_type(raw);
            assert_eq!(classify_image_type(&norm), Ok(Some(FrameType::Bias)));
        }
        for raw in ["Dark Flat", "DARKFLAT", "Flat Dark", "FLATDARK"] {
            let norm = normalize_image_type(raw);
            assert_eq!(classify_image_type(&norm), Ok(Some(FrameType::DarkFlat)));
        }
        assert_eq!(
            classify_image_type(&normalize_image_type("Flat Field")),
            Ok(Some(FrameType::Flat))
        );
    }

    #[test]
    fn focus_and_align_frames_are_skipped_not_imported() {
        // Ekos drops these into the capture directory. Importing them as lights
        // would inflate every integration total.
        for raw in ["Focus", "AUTOFOCUS", "Align", "SNAPSHOT", "Preview"] {
            let m = meta(&[("IMAGETYP", &format!("'{raw}'"))]);
            assert!(
                m.skip_reason.is_some(),
                "{raw} should be skipped, got {:?}",
                m.frame_type
            );
            assert_eq!(m.frame_type, None);
        }
    }

    #[test]
    fn asiair_frame_keyword_is_accepted() {
        let m = meta(&[("FRAME", "'Light'")]);
        assert_eq!(m.frame_type, Some(FrameType::Light));
    }

    #[test]
    fn missing_imagetyp_falls_back_to_the_deepest_matching_directory() {
        let m = meta_with_path(&[], Some("/data/M31/Darks/frame_001.fits"));
        assert_eq!(m.frame_type, Some(FrameType::Dark));
        assert!(m.confidence < 1.0, "a path guess must not be full confidence");

        // The deepest match wins: `Light` is closer to the file than `Flats`.
        let m = meta_with_path(&[], Some("/data/Flats/M31/Light/x.fits"));
        assert_eq!(m.frame_type, Some(FrameType::Light));
    }

    #[test]
    fn no_type_information_at_all_is_low_confidence() {
        let m = meta_with_path(&[], Some("/data/session/x.fits"));
        assert_eq!(m.frame_type, None);
        assert!(m.needs_review());
    }

    // ── What gets archived ───────────────────────────────────────────────────

    fn decision(extra: &[(&str, &str)]) -> ArchiveDecision {
        archive_decision(&meta(extra))
    }

    #[test]
    fn a_light_is_archived() {
        assert_eq!(decision(&[("IMAGETYP", "'Light Frame'")]), ArchiveDecision::Light);
    }

    #[test]
    fn a_file_with_no_type_at_all_is_archived_but_reviewed() {
        let m = meta_with_path(&[], Some("/data/session/x.fits"));
        assert_eq!(archive_decision(&m), ArchiveDecision::Light);
        assert!(m.needs_review());
    }

    #[test]
    fn raw_calibration_frames_are_turned_away_with_the_reason() {
        for (raw, needle) in [
            ("Dark Frame", "Masters page"),
            ("Bias Frame", "Masters page"),
            ("Flat Field", "not kept"),
            ("Dark Flat", "not kept"),
        ] {
            match decision(&[("IMAGETYP", &format!("'{raw}'"))]) {
                ArchiveDecision::Skip(why) => assert!(why.contains(needle), "{raw}: {why}"),
                other => panic!("{raw} was {other:?}"),
            }
        }
    }

    /// "Master Dark" is not a frame type the classifier knows; without the
    /// master check first it would fall through to "unrecognised, so a light".
    #[test]
    fn masters_are_recognised_before_the_light_default() {
        for raw in ["Master Dark", "MASTERFLAT", "Master_Bias", "masterdark"] {
            let m = meta(&[("IMAGETYP", &format!("'{raw}'"))]);
            assert!(m.is_master, "{raw}");
            assert!(
                matches!(archive_decision(&m), ArchiveDecision::Skip(ref w) if w.starts_with("master")),
                "{raw}"
            );
        }
        assert_eq!(master_type_from_image_type("Master Dark"), Some(FrameType::Dark));
        assert_eq!(master_type_from_image_type("MasterFlat"), Some(FrameType::Flat));
        assert_eq!(master_type_from_image_type("Dark"), None);
        assert_eq!(master_type_from_image_type("Master Light"), None);
    }

    #[test]
    fn an_integration_is_not_a_sub() {
        for k in ["STACKCNT", "NCOMBINE"] {
            match decision(&[("IMAGETYP", "'Light Frame'"), (k, "42")]) {
                ArchiveDecision::Skip(why) => assert!(why.contains("42"), "{why}"),
                other => panic!("{k}: {other:?}"),
            }
        }
        // A count of one is a single sub that a tool annotated.
        assert_eq!(
            decision(&[("IMAGETYP", "'Light Frame'"), ("NCOMBINE", "1")]),
            ArchiveDecision::Light
        );
    }

    #[test]
    fn colour_lights_are_archived_and_cubes_are_not() {
        let rgb = meta(&[("NAXIS", "3"), ("NAXIS3", "3"), ("IMAGETYP", "'Light'")]);
        assert_eq!(rgb.color_planes, 3);
        assert_eq!(archive_decision(&rgb), ArchiveDecision::Light);
        let cube = meta(&[("NAXIS", "3"), ("NAXIS3", "12"), ("IMAGETYP", "'Light'")]);
        assert!(matches!(archive_decision(&cube), ArchiveDecision::Skip(_)));
    }

    // ── Calibration evidence ─────────────────────────────────────────────────

    #[test]
    fn an_integer_light_with_no_calibration_trace_looks_raw() {
        let m = meta(&[("IMAGETYP", "'Light Frame'"), ("SWCREATE", "'N.I.N.A.'")]);
        assert!(m.calibration.looks_raw());
        assert_eq!(m.calibration.calibrated_by, None);
    }

    #[test]
    fn float_samples_alone_are_enough_not_to_look_raw() {
        let m = meta(&[("BITPIX", "-32")]);
        assert!(m.calibration.float_samples);
        assert!(!m.calibration.looks_raw());
    }

    #[test]
    fn calibration_cards_are_recognised() {
        let m = meta(&[("CALSTAT", "'BDF'")]);
        assert!(!m.calibration.looks_raw());
        assert_eq!(m.calibration.calibrated_by, Some("maxim"));

        let m = meta(&[("PEDESTAL", "100")]);
        assert!(!m.calibration.looks_raw());

        let m = meta(&[("HISTORY", "ImageCalibration.masterDark.fileName: x.xisf")]);
        assert!(!m.calibration.looks_raw());
        assert_eq!(m.calibration.calibrated_by, Some("pixinsight"));
    }

    #[test]
    fn siril_is_recognised_by_its_program_card_or_its_prefix() {
        let m = meta(&[("SWCREATE", "'N.I.N.A.'"), ("PROGRAM", "'Siril v1.2.4'")]);
        assert_eq!(m.calibration.calibrated_by, Some("siril"));
        assert!(!m.calibration.looks_raw());

        let m = meta_with_path(&[], Some("/process/pp_light_00001.fit"));
        assert_eq!(m.calibration.calibrated_by, Some("siril"));
        assert!(!m.calibration.looks_raw());
    }

    // ── Binning ──────────────────────────────────────────────────────────────

    #[test]
    fn binning_reads_all_three_conventions() {
        assert_eq!(meta(&[("XBINNING", "2"), ("YBINNING", "2")]).bin_x, 2);
        let m = meta(&[("BINNING", "'2x2'")]);
        assert_eq!((m.bin_x, m.bin_y), (2, 2));
        let m = meta(&[("BINNING", "3")]);
        assert_eq!((m.bin_x, m.bin_y), (3, 3));
        // Nothing at all means unbinned, not zero.
        let m = meta(&[]);
        assert_eq!((m.bin_x, m.bin_y), (1, 1));
    }

    // ── Coordinates ──────────────────────────────────────────────────────────

    #[test]
    fn objctra_is_hours_and_becomes_degrees() {
        // M31: 00h42m44.3s = 10.684 deg.
        let m = meta(&[("OBJCTRA", "'00 42 44.3'"), ("OBJCTDEC", "'+41 16 09'")]);
        let ra = m.ra_j2000_deg.unwrap();
        assert!((ra - 10.6846).abs() < 0.001, "got {ra}");
        assert!((m.dec_j2000_deg.unwrap() - 41.2692).abs() < 0.001);
        assert_eq!(m.coord_source, CoordSource::Objct);
    }

    #[test]
    fn negative_declination_applies_the_sign_to_the_whole_value() {
        // -00 12 30 is -0.2083 deg, not +0.2083.
        let v = parse_sexagesimal("-00 12 30").unwrap();
        assert!((v + 0.208333).abs() < 1e-5, "got {v}");
        let v = parse_sexagesimal("-41:16:09").unwrap();
        assert!((v + 41.2692).abs() < 1e-4, "got {v}");
    }

    #[test]
    fn sexagesimal_rejects_out_of_range_fields() {
        assert_eq!(parse_sexagesimal("10 75 00"), None);
        assert_eq!(parse_sexagesimal(""), None);
    }

    #[test]
    fn a_plate_solve_beats_the_mount_coordinates() {
        let m = meta(&[
            ("CTYPE1", "'RA---TAN'"),
            ("CTYPE2", "'DEC--TAN'"),
            ("CRVAL1", "10.6847"),
            ("CRVAL2", "41.2690"),
            ("OBJCTRA", "'00 40 00'"),
            ("OBJCTDEC", "'+40 00 00'"),
        ]);
        assert_eq!(m.coord_source, CoordSource::Wcs);
        assert!((m.ra_j2000_deg.unwrap() - 10.6847).abs() < 1e-6);
    }

    #[test]
    fn wcs_cd_matrix_yields_scale_and_rotation() {
        // A pure rotation of 0 deg with 1 arcsec/px: CD1_1 = -1/3600, CD2_2 = 1/3600.
        let m = meta(&[
            ("CTYPE1", "'RA---TAN'"),
            ("CRVAL1", "10.0"),
            ("CRVAL2", "41.0"),
            ("CD1_1", "-0.000277778"),
            ("CD1_2", "0.0"),
            ("CD2_1", "0.0"),
            ("CD2_2", "0.000277778"),
        ]);
        let scale = m.wcs_scale_asec.unwrap();
        assert!((scale - 1.0).abs() < 0.001, "got {scale}");
        assert!((m.rotation_deg.unwrap() - 0.0).abs() < 0.01);
    }

    #[test]
    fn ra_wraps_into_zero_to_360() {
        let m = meta(&[("RA", "-10.0"), ("DEC", "20.0")]);
        assert!((m.ra_j2000_deg.unwrap() - 350.0).abs() < 1e-9);
    }

    #[test]
    fn ambiguous_ra_is_resolved_against_objctra() {
        // RA=0.712 with OBJCTRA=00 42 44 means RA is in hours.
        let m = meta(&[
            ("RA", "0.71231"),
            ("DEC", "41.269"),
            ("OBJCTRA", "'00 42 44.3'"),
            ("OBJCTDEC", "'+41 16 09'"),
        ]);
        assert!(
            (m.ra_j2000_deg.unwrap() - 10.6846).abs() < 0.01,
            "got {:?}",
            m.ra_j2000_deg
        );
    }

    // ── ROI ──────────────────────────────────────────────────────────────────

    #[test]
    fn roi_origin_is_captured_when_present() {
        let m = meta(&[("XORGSUBF", "1024"), ("YORGSUBF", "512")]);
        assert_eq!((m.roi_x, m.roi_y), (Some(1024), Some(512)));
        let m = meta(&[]);
        assert_eq!((m.roi_x, m.roi_y), (None, None));
    }

    // ── Row order and Bayer ──────────────────────────────────────────────────

    #[test]
    fn row_order_and_bayer_are_read() {
        let m = meta(&[("ROWORDER", "'BOTTOM-UP'"), ("BAYERPAT", "'RGGB'")]);
        assert_eq!(m.row_order, Some(RowOrder::BottomUp));
        assert_eq!(m.bayer_pattern, Some(BayerPattern::RGGB));
    }

    // ── Placeholder text ─────────────────────────────────────────────────────

    #[test]
    fn placeholder_text_values_are_treated_as_absent() {
        // 'None' as a filter name must not create a filter called "None"; the
        // resolver has a dedicated sentinel row for filterless rigs.
        let m = meta(&[("FILTER", "'None'"), ("TELESCOP", "''"), ("OBJECT", "'Unknown'")]);
        assert_eq!(m.filter_text, None);
        assert_eq!(m.telescope_text, None);
        assert_eq!(m.object_text, None);
    }

    // ── A realistic Ekos header end to end ───────────────────────────────────

    #[test]
    fn a_representative_ekos_light_extracts_cleanly() {
        let m = meta(&[
            ("IMAGETYP", "'Light Frame'"),
            ("EXPTIME", "300.0"),
            ("EXPOSURE", "300.0"),
            ("GAIN", "100"),
            ("OFFSET", "30"),
            ("EGAIN", "0.2513"),
            ("XBINNING", "1"),
            ("YBINNING", "1"),
            ("CCD-TEMP", "-9.8"),
            ("SET-TEMP", "-10.0"),
            ("DATE-OBS", "'2026-07-25T22:14:03.250'"),
            ("FILTER", "'Ha'"),
            ("OBJECT", "'M 31'"),
            ("INSTRUME", "'ZWO ASI2600MM Pro'"),
            ("TELESCOP", "'Esprit 100'"),
            ("FOCALLEN", "550.0"),
            ("XPIXSZ", "3.76"),
            ("ROWORDER", "'BOTTOM-UP'"),
            ("SITELAT", "'45 45 00'"),
            ("SITELONG", "'4 51 00'"),
            ("OBJCTRA", "'00 42 44.3'"),
            ("OBJCTDEC", "'+41 16 09'"),
            ("SWCREATE", "'Ekos 3.7.0'"),
        ]);

        assert_eq!(m.frame_type, Some(FrameType::Light));
        assert_eq!(m.exposure_s, Some(300.0));
        assert_eq!(m.gain, Some(100));
        assert_eq!(m.offset_adu, Some(30));
        assert_eq!(m.set_temp_c, Some(-10.0));
        assert_eq!(m.temp_source, TempSource::Set);
        assert_eq!(m.ccd_temp_c, Some(-9.8));
        assert_eq!(m.filter_text.as_deref(), Some("Ha"));
        assert_eq!(m.object_text.as_deref(), Some("M 31"));
        assert_eq!(m.instrument_text.as_deref(), Some("ZWO ASI2600MM Pro"));
        assert_eq!(m.focal_length_mm, Some(550.0));
        assert_eq!(m.pixel_size_um, Some(3.76));
        assert_eq!(m.row_order, Some(RowOrder::BottomUp));
        assert!((m.site_lat_deg.unwrap() - 45.75).abs() < 1e-6);
        assert_eq!(m.coord_source, CoordSource::Objct);
        assert_eq!(m.confidence, 1.0, "warnings: {:?}", m.warnings);
        assert!(!m.needs_review());
    }
}
