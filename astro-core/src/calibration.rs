//! Deciding which master bias and master dark in the library fit a set of lights.
//!
//! The library keeps masters, not the frames they were built from, and it does
//! not calibrate anything: lights arrive already calibrated by Siril, PixInsight
//! or N.I.N.A. What it answers is the question you have *before* calibrating —
//! "which of my masters fits these lights?" — and that answer is computed on
//! demand from the rules below rather than stored, because it changes every time
//! a master is imported or retired and nothing downstream depends on it.
//!
//! Bias and darks are properties of the camera, not of a night or a target, so
//! the library is shared: one master dark serves every session and every project
//! shot with the same camera settings. Flats are not here at all. A flat belongs
//! to one night's optics, it was applied before the lights arrived, and keeping
//! it would only invite reusing it where it does not apply.
//!
//! The rules are pure functions for three reasons: they need to be exhaustively
//! unit-testable without a database, they need to produce an *explanation* the
//! UI can render (both for matches and for rejections), and they compile to wasm
//! so the frontend deserializes the same types the server produced.
//!
//! The database's job is only the indexable part: fetch masters whose
//! calibration signature is equal. Everything judgemental happens here.
//!
//! # Scoring convention
//!
//! Score is a **sum of penalties, lower is better**, and 0 is a perfect match.
//! This is the opposite of the usual "higher is better" and is chosen
//! deliberately: penalties compose additively without needing a normalisation
//! constant, and a new rule can be added without rebalancing the existing ones.

use serde::{Deserialize, Serialize};

use crate::model::MasterType;

/// The identity a light and its masters must share exactly.
///
/// In the database this is one stored, indexed TEXT column — generated, with the
/// same expression, on both `frames` and `masters` — so the hard eligibility
/// test is a single equality rather than six comparisons. It is reproduced here
/// as a struct so a rejection can say *which* component differed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibSignature {
    pub camera_id: i64,
    pub bin_x: u32,
    pub bin_y: u32,
    pub gain: Option<i64>,
    pub offset_adu: Option<i64>,
    pub width_px: u32,
    pub height_px: u32,
    pub readout_mode: Option<String>,
}

impl CalibSignature {
    /// The canonical string form, which must match the `calib_sig` generated
    /// columns in the schema exactly. `-1` stands in for NULL so that two frames
    /// with unknown gain compare equal to each other but not to gain 0.
    pub fn to_key(&self) -> String {
        format!(
            "{}|{}x{}|g{}|o{}|{}x{}|{}",
            self.camera_id,
            self.bin_x,
            self.bin_y,
            self.gain.unwrap_or(-1),
            self.offset_adu.unwrap_or(-1),
            self.width_px,
            self.height_px,
            self.readout_mode.as_deref().unwrap_or("")
        )
    }

    /// Everything except the frame dimensions. Used for the ROI path, where a
    /// cropped light legitimately has different dimensions from a full-frame
    /// master but must agree on everything else.
    fn matches_ignoring_dimensions(&self, other: &CalibSignature) -> Option<&'static str> {
        if self.camera_id != other.camera_id {
            return Some("camera");
        }
        if self.bin_x != other.bin_x || self.bin_y != other.bin_y {
            return Some("binning");
        }
        if self.gain != other.gain {
            return Some("gain");
        }
        if self.offset_adu != other.offset_adu {
            return Some("offset");
        }
        if self.readout_mode != other.readout_mode {
            return Some("readout mode");
        }
        None
    }
}

/// A cropped readout's position within the full sensor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Roi {
    pub x: u32,
    pub y: u32,
}

/// The light frames being matched, collapsed into the tuple that fully
/// determines the answer.
///
/// Bucketing into classes is what keeps this cheap: a session of 300 lights on
/// one target through one filter is a single class, so it costs one candidate
/// query per master type instead of 600.
#[derive(Debug, Clone)]
pub struct CalibClass {
    pub signature: CalibSignature,
    /// Set only when the lights are a cropped readout whose origin is known.
    pub roi: Option<Roi>,
    pub exposure_s: f64,
    /// The cooler setpoint, or — when the writer omitted `SET-TEMP` — the
    /// rounded sensor temperature, with `temp_is_setpoint` false.
    pub set_temp_c: Option<f64>,
    pub ccd_temp_c: Option<f64>,
    /// True when `set_temp_c` came from a real `SET-TEMP` card. A setpoint
    /// derived from `CCD-TEMP` gets a widened tolerance.
    pub temp_is_setpoint: bool,
    /// Decimal days, so age arithmetic is a subtraction.
    pub obs_day: f64,
    /// Which temperature a dark is matched on. A cooled camera holds a commanded
    /// setpoint, so its darks are compared on it and carry an age limit; an
    /// uncooled one tracks ambient, so the measured `CCD-TEMP` is all there is.
    pub camera_is_cooled: bool,
    pub camera_has_amp_glow: bool,
    /// Per-camera override of the global dark age limit.
    pub camera_dark_max_age_days: Option<f64>,
}

/// One master in the library, with the fields the rules compare.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: i64,
    pub signature: CalibSignature,
    pub exposure_s: Option<f64>,
    /// Setpoint, or the rounded sensor temperature when `temp_is_setpoint` is
    /// false — the same convention as [`CalibClass::set_temp_c`].
    pub set_temp_c: Option<f64>,
    pub ccd_temp_c: Option<f64>,
    pub temp_is_setpoint: bool,
    pub obs_day: f64,
    /// How many frames went into the master; `None` when the importer could not
    /// tell, which is costed like a thin set rather than assumed to be plenty.
    pub frame_count: Option<i64>,
    /// A bias-subtracted master dark can be scaled to a different exposure. One
    /// that still contains the bias pedestal cannot — scaling would scale the
    /// pedestal too.
    pub is_scalable: bool,
}

/// A single scoring rule's contribution, kept so the UI can show its work.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    pub name: String,
    /// The measured difference this penalty was computed from, when there is one.
    pub delta: Option<f64>,
    pub penalty: f64,
    pub detail: Option<String>,
}

impl Rule {
    fn with_delta(name: &str, delta: f64, penalty: f64) -> Self {
        Rule {
            name: name.to_string(),
            delta: Some(delta),
            penalty,
            detail: None,
        }
    }

    fn detailed(name: &str, penalty: f64, detail: impl Into<String>) -> Self {
        Rule {
            name: name.to_string(),
            delta: None,
            penalty,
            detail: Some(detail.into()),
        }
    }
}

/// The verdict for one candidate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "lowercase")]
pub enum Eligibility {
    Eligible { score: f64, rules: Vec<Rule> },
    /// Carries the rule that rejected it and a sentence the UI can show. A
    /// missing master with a reason ("nearest dark is 300 s, yours is 180 s") is
    /// far more actionable than an empty list.
    Rejected { rule: String, why: String },
}

impl Eligibility {
    pub fn score(&self) -> Option<f64> {
        match self {
            Eligibility::Eligible { score, .. } => Some(*score),
            Eligibility::Rejected { .. } => None,
        }
    }

    pub fn is_eligible(&self) -> bool {
        matches!(self, Eligibility::Eligible { .. })
    }

    fn reject(rule: &str, why: impl Into<String>) -> Self {
        Eligibility::Rejected {
            rule: rule.to_string(),
            why: why.into(),
        }
    }
}

/// Tunable thresholds. Persisted in the `meta` table so they can be changed
/// without a rebuild; the defaults here are what a careful imager would pick.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchConfig {
    /// Cooled cameras: how far the dark's setpoint may differ from the light's.
    /// Dark current roughly doubles every 6 °C, so 1 °C is ~12% — tight enough
    /// to matter, loose enough to tolerate a cooler that undershoots.
    pub dark_temp_tolerance_c: f64,
    /// Widened tolerance when either setpoint was inferred from `CCD-TEMP`
    /// rather than read from `SET-TEMP`.
    pub dark_temp_tolerance_derived_c: f64,
    /// Uncooled cameras: how far the *actual* sensor temperature may differ.
    pub uncooled_temp_tolerance_c: f64,
    /// Default cap on how old a cooled camera's dark may be.
    pub dark_max_age_days: f64,
    /// Fractional exposure mismatch tolerated for a non-scalable dark.
    pub dark_exposure_tolerance: f64,
    /// Bounds on the exposure ratio for a scalable (bias-subtracted) master.
    /// Beyond these the noise scaling stops being a reasonable approximation.
    pub dark_scale_min_ratio: f64,
    pub dark_scale_max_ratio: f64,
}

impl Default for MatchConfig {
    fn default() -> Self {
        MatchConfig {
            dark_temp_tolerance_c: 1.0,
            dark_temp_tolerance_derived_c: 2.0,
            uncooled_temp_tolerance_c: 3.0,
            dark_max_age_days: 365.0,
            dark_exposure_tolerance: 0.02,
            dark_scale_min_ratio: 0.25,
            dark_scale_max_ratio: 4.0,
        }
    }
}

/// What an uncooled dark costs when a temperature is missing on either side.
///
/// Large on purpose. With the library shared across nights, the temperature is
/// the only thing that stops a July dark scoring perfectly against a January
/// light on a camera with no cooler — so "unknown" must never read as "equal".
/// It stays a penalty rather than a rejection because a master imported from
/// a tool that drops `CCD-TEMP` is still better than nothing, and the reason
/// line says what is missing.
const UNKNOWN_TEMP_PENALTY: f64 = 15.0;

// ── Bias ─────────────────────────────────────────────────────────────────────

/// Bias frames capture the read pedestal. They are exposure-independent by
/// definition and nearly temperature-independent, so the only hard requirement
/// is an identical calibration signature. There is deliberately **no age limit**:
/// a sensor's bias structure is stable for months to years.
pub fn score_bias(class: &CalibClass, cand: &Candidate, _cfg: &MatchConfig) -> Eligibility {
    let mut rules = Vec::new();
    if let Err(e) = check_signature(class, cand, &mut rules) {
        return e;
    }

    push_age_penalty(class, cand, 0.02, 20.0, &mut rules);
    push_thin_set_penalty(cand, 25, 0.4, &mut rules);

    // Temperature is a weak tiebreaker only — bias barely varies with it.
    if let (Some(a), Some(b)) = (class.set_temp_c, cand.set_temp_c) {
        let d = (a - b).abs();
        if d > 0.0 {
            rules.push(Rule::with_delta("set_temp", d, 0.1 * d));
        }
    }

    eligible(rules)
}

// ── Dark ─────────────────────────────────────────────────────────────────────

/// Dark frames capture thermal signal, which depends on both exposure time and
/// sensor temperature — hence the two hard gates below.
///
/// A cooled camera holds a commanded setpoint, so a dark shot at −10 °C in
/// January is still valid in July, within an age limit for sensor drift. An
/// uncooled camera tracks ambient, so its darks are only as good as the match
/// between the sensor temperatures, and a summer dark on a winter light would
/// over-subtract badly.
pub fn score_dark(class: &CalibClass, cand: &Candidate, cfg: &MatchConfig) -> Eligibility {
    let mut rules = Vec::new();
    if let Err(e) = check_signature(class, cand, &mut rules) {
        return e;
    }

    // ── Exposure ─────────────────────────────────────────────────────────────
    let cand_exp = match cand.exposure_s {
        Some(e) => e,
        None => return Eligibility::reject("exposure", "master has no exposure time recorded"),
    };
    let ratio = if cand_exp > 0.0 {
        class.exposure_s / cand_exp
    } else {
        return Eligibility::reject("exposure", "master exposure time is zero");
    };

    if (ratio - 1.0).abs() <= cfg.dark_exposure_tolerance {
        // Close enough to use directly.
    } else if cand.is_scalable {
        if ratio < cfg.dark_scale_min_ratio || ratio > cfg.dark_scale_max_ratio {
            return Eligibility::reject(
                "exposure",
                format!(
                    "scaling {cand_exp:.0}s to {:.0}s is a {ratio:.2}x stretch, outside the {}–{}x limit",
                    class.exposure_s, cfg.dark_scale_min_ratio, cfg.dark_scale_max_ratio
                ),
            );
        }
        rules.push(Rule::with_delta(
            "exposure_scaled",
            ratio,
            6.0 * ratio.ln().abs(),
        ));
    } else {
        return Eligibility::reject(
            "exposure",
            format!(
                "dark is {cand_exp:.0}s but the light is {:.0}s, and it is not marked scalable (only a bias-subtracted dark may be scaled to another exposure)",
                class.exposure_s
            ),
        );
    }

    // ── Temperature ──────────────────────────────────────────────────────────
    if class.camera_is_cooled {
        let tolerance = if class.temp_is_setpoint && cand.temp_is_setpoint {
            cfg.dark_temp_tolerance_c
        } else {
            cfg.dark_temp_tolerance_derived_c
        };

        let (light_t, cand_t) = match (class.set_temp_c, cand.set_temp_c) {
            (Some(a), Some(b)) => (a, b),
            _ => {
                return Eligibility::reject(
                    "set_temp",
                    "a cooled camera's darks are matched on setpoint, but one side has no temperature recorded",
                );
            }
        };
        let d = (light_t - cand_t).abs();
        if d > tolerance {
            return Eligibility::reject(
                "set_temp",
                format!(
                    "dark is at {cand_t:.1}°C but the light is at {light_t:.1}°C ({d:.1}°C apart, limit {tolerance:.1}°C)"
                ),
            );
        }
        if d > 0.0 {
            rules.push(Rule::with_delta("set_temp", d, 6.0 * d));
        }

        let max_age = class
            .camera_dark_max_age_days
            .unwrap_or(cfg.dark_max_age_days);
        let age = (class.obs_day - cand.obs_day).abs();
        if age > max_age {
            return Eligibility::reject(
                "age",
                format!("dark is {age:.0} days from this light, past the {max_age:.0} day limit for this camera"),
            );
        }
        // Amp glow drifts with sensor ageing more than plain dark current does.
        let rate = if class.camera_has_amp_glow { 0.02 } else { 0.01 };
        if age > 0.0 {
            rules.push(Rule::with_delta("age", age, rate * age));
        }
    } else {
        match (class.ccd_temp_c, cand.ccd_temp_c) {
            (Some(a), Some(b)) => {
                let d = (a - b).abs();
                if d > cfg.uncooled_temp_tolerance_c {
                    return Eligibility::reject(
                        "ccd_temp",
                        format!(
                            "sensor was at {b:.1}°C for the dark and {a:.1}°C for the light ({d:.1}°C apart, limit {:.1}°C)",
                            cfg.uncooled_temp_tolerance_c
                        ),
                    );
                }
                if d > 0.0 {
                    rules.push(Rule::with_delta("ccd_temp", d, 3.0 * d));
                }
            }
            (light, _) => {
                rules.push(Rule::detailed(
                    "unknown_temp",
                    UNKNOWN_TEMP_PENALTY,
                    if light.is_none() {
                        "the lights record no sensor temperature, so this uncooled dark cannot be checked against them"
                    } else {
                        "this master records no sensor temperature, so it cannot be checked against an uncooled camera's lights"
                    },
                ));
            }
        }
        // Without a cooler, nights apart usually means degrees apart; a weak
        // nudge towards the nearest night breaks ties the temperatures cannot.
        push_age_penalty(class, cand, 0.01, 10.0, &mut rules);
    }

    push_thin_set_penalty(cand, 20, 0.5, &mut rules);
    eligible(rules)
}

// ── Ranking ──────────────────────────────────────────────────────────────────

/// A candidate paired with its verdict, ready to rank.
#[derive(Debug, Clone)]
pub struct ScoredCandidate {
    pub candidate: Candidate,
    pub eligibility: Eligibility,
}

/// Score every candidate and return them best-first, eligible ones ahead of
/// rejected ones.
///
/// Rejected candidates are kept rather than filtered out: when nothing matches,
/// the *nearest miss* and its reason is the single most useful thing to show.
pub fn rank(
    class: &CalibClass,
    candidates: Vec<Candidate>,
    kind: MasterType,
    cfg: &MatchConfig,
) -> Vec<ScoredCandidate> {
    let mut scored: Vec<ScoredCandidate> = candidates
        .into_iter()
        .map(|c| {
            let eligibility = match kind {
                MasterType::Bias => score_bias(class, &c, cfg),
                MasterType::Dark => score_dark(class, &c, cfg),
            };
            ScoredCandidate {
                candidate: c,
                eligibility,
            }
        })
        .collect();

    // Deterministic ordering all the way down, so the same library always gives
    // the same answer.
    scored.sort_by(|a, b| match (a.eligibility.score(), b.eligibility.score()) {
        (Some(x), Some(y)) => x
            .partial_cmp(&y)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                b.candidate
                    .frame_count
                    .unwrap_or(0)
                    .cmp(&a.candidate.frame_count.unwrap_or(0))
            })
            .then_with(|| {
                age_of(class, a)
                    .partial_cmp(&age_of(class, b))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.candidate.id.cmp(&b.candidate.id)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        // Among rejections, prefer the closest in time — that is the one most
        // likely to be what the user meant to use.
        (None, None) => age_of(class, a)
            .partial_cmp(&age_of(class, b))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.candidate.id.cmp(&b.candidate.id)),
    });

    scored
}

fn age_of(class: &CalibClass, s: &ScoredCandidate) -> f64 {
    (class.obs_day - s.candidate.obs_day).abs()
}

// ── Shared rule helpers ──────────────────────────────────────────────────────

/// The hard equality gate, plus the ROI exception.
///
/// A cropped light can legitimately use a full-frame master, but only if we
/// know *where* the crop sits — otherwise the master would be applied to the
/// wrong pixels, which is worse than not applying it at all.
fn check_signature(
    class: &CalibClass,
    cand: &Candidate,
    rules: &mut Vec<Rule>,
) -> Result<(), Eligibility> {
    if class.signature == cand.signature {
        return Ok(());
    }

    if let Some(field) = class
        .signature
        .matches_ignoring_dimensions(&cand.signature)
    {
        return Err(Eligibility::reject(
            "signature",
            format!("{field} does not match"),
        ));
    }

    // Dimensions differ but everything else agrees: the ROI path.
    let roi = match class.roi {
        Some(r) => r,
        None => {
            return Err(Eligibility::reject(
                "dimensions",
                format!(
                    "frame is {}x{} but the master is {}x{}, and this light records no subframe origin so the master cannot be cropped to fit",
                    class.signature.width_px,
                    class.signature.height_px,
                    cand.signature.width_px,
                    cand.signature.height_px
                ),
            ));
        }
    };

    // The master must be the larger frame, and must fully contain the crop.
    let fits = roi.x + class.signature.width_px <= cand.signature.width_px
        && roi.y + class.signature.height_px <= cand.signature.height_px;

    if !fits {
        return Err(Eligibility::reject(
            "dimensions",
            format!(
                "this light's {}x{} subframe at ({}, {}) does not fit inside the master's {}x{}",
                class.signature.width_px,
                class.signature.height_px,
                roi.x,
                roi.y,
                cand.signature.width_px,
                cand.signature.height_px
            ),
        ));
    }

    rules.push(Rule::detailed(
        "crop",
        1.0,
        format!(
            "master must be cropped to {}x{} at ({}, {}) before use",
            class.signature.width_px, class.signature.height_px, roi.x, roi.y
        ),
    ));
    Ok(())
}

fn push_age_penalty(
    class: &CalibClass,
    cand: &Candidate,
    per_day: f64,
    cap: f64,
    rules: &mut Vec<Rule>,
) {
    let age = (class.obs_day - cand.obs_day).abs();
    if age > 0.0 {
        rules.push(Rule::with_delta("age", age, (per_day * age).min(cap)));
    }
}

/// Penalise masters built from too few frames: the residual noise a master
/// leaves behind scales as 1/sqrt(n), so a 5-frame master is meaningfully worse
/// than a 30. An unknown count is costed as if it were half the ideal.
fn push_thin_set_penalty(cand: &Candidate, ideal: i64, per_frame: f64, rules: &mut Vec<Rule>) {
    let (count, detail) = match cand.frame_count {
        Some(n) => (n, format!("built from {n} frames; {ideal} would be better")),
        None => (
            ideal / 2,
            "the number of frames it was built from is unknown".to_string(),
        ),
    };
    let missing = (ideal - count).max(0);
    if missing > 0 {
        rules.push(Rule::detailed("thin_set", missing as f64 * per_frame, detail));
    }
}

fn eligible(rules: Vec<Rule>) -> Eligibility {
    let score = rules.iter().map(|r| r.penalty).sum();
    Eligibility::Eligible { score, rules }
}

// ── Wire types ───────────────────────────────────────────────────────────────
//
// What `/api/{sessions,projects,frames}/:id/masters` and `/api/masters/suggest`
// return. They live here rather than in the server so the frontend deserializes
// exactly what the server serialized: a shape change is a build error, not an
// empty panel. Owned strings throughout, so they are `DeserializeOwned`.

/// The lights a suggestion is for, described the way the UI shows them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LightClass {
    pub camera_id: i64,
    pub camera_name: String,
    pub camera_is_cooled: bool,
    pub gain: Option<i64>,
    pub offset_adu: Option<i64>,
    pub bin_x: u32,
    pub bin_y: u32,
    pub width_px: u32,
    pub height_px: u32,
    pub readout_mode: Option<String>,
    pub exposure_s: f64,
    pub set_temp_c: Option<f64>,
    pub ccd_temp_c: Option<f64>,
    pub temp_is_setpoint: bool,
    pub first_obs_utc: Option<String>,
    pub light_count: i64,
    pub total_exposure_s: f64,
}

/// Enough of a master to name it and link to it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MasterRef {
    pub id: i64,
    pub master_type: MasterType,
    pub name: Option<String>,
    pub exposure_s: Option<f64>,
    pub set_temp_c: Option<f64>,
    pub ccd_temp_c: Option<f64>,
    pub frame_count: Option<i64>,
    pub is_scalable: bool,
    pub obs_start_utc: Option<String>,
    pub file_size: i64,
}

/// An eligible master and the rules that priced it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scored {
    pub master: MasterRef,
    pub score: f64,
    pub rules: Vec<Rule>,
}

/// A master that was considered and refused, with the reason.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NearMiss {
    pub master: MasterRef,
    pub rule: String,
    pub why: String,
}

/// The answer for one master type: the best fit, the runners-up, and — when
/// nothing fits — why the nearest ones did not.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct RoleSuggestion {
    pub best: Option<Scored>,
    pub alternatives: Vec<Scored>,
    pub near_misses: Vec<NearMiss>,
}

impl RoleSuggestion {
    /// Fold a ranked list into the wire shape, keeping at most `keep` of each
    /// kind. `master_of` maps a candidate id back to its descriptive row.
    pub fn from_ranked(
        ranked: Vec<ScoredCandidate>,
        keep: usize,
        mut master_of: impl FnMut(i64) -> Option<MasterRef>,
    ) -> Self {
        let mut out = RoleSuggestion::default();
        for s in ranked {
            let Some(master) = master_of(s.candidate.id) else {
                continue;
            };
            match s.eligibility {
                Eligibility::Eligible { score, rules } => {
                    let scored = Scored {
                        master,
                        score,
                        rules,
                    };
                    if out.best.is_none() {
                        out.best = Some(scored);
                    } else if out.alternatives.len() < keep {
                        out.alternatives.push(scored);
                    }
                }
                Eligibility::Rejected { rule, why } => {
                    if out.near_misses.len() < keep {
                        out.near_misses.push(NearMiss { master, rule, why });
                    }
                }
            }
        }
        out
    }
}

/// One light class with its bias and dark suggestions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClassSuggestion {
    pub class: LightClass,
    pub bias: RoleSuggestion,
    pub dark: RoleSuggestion,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SuggestResponse {
    pub classes: Vec<ClassSuggestion>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig() -> CalibSignature {
        CalibSignature {
            camera_id: 1,
            bin_x: 1,
            bin_y: 1,
            gain: Some(100),
            offset_adu: Some(30),
            width_px: 6248,
            height_px: 4176,
            readout_mode: None,
        }
    }

    fn cooled_class() -> CalibClass {
        CalibClass {
            signature: sig(),
            roi: None,
            exposure_s: 300.0,
            set_temp_c: Some(-10.0),
            ccd_temp_c: Some(-10.0),
            temp_is_setpoint: true,
            obs_day: 1000.0,
            camera_is_cooled: true,
            camera_has_amp_glow: false,
            camera_dark_max_age_days: None,
        }
    }

    fn uncooled_class() -> CalibClass {
        CalibClass {
            set_temp_c: None,
            ccd_temp_c: Some(12.0),
            temp_is_setpoint: false,
            camera_is_cooled: false,
            ..cooled_class()
        }
    }

    fn candidate() -> Candidate {
        Candidate {
            id: 1,
            signature: sig(),
            exposure_s: Some(300.0),
            set_temp_c: Some(-10.0),
            ccd_temp_c: Some(-10.0),
            temp_is_setpoint: true,
            obs_day: 1000.0,
            frame_count: Some(30),
            is_scalable: false,
        }
    }

    fn why(e: &Eligibility) -> String {
        match e {
            Eligibility::Rejected { why, .. } => why.clone(),
            Eligibility::Eligible { .. } => "eligible".into(),
        }
    }

    fn rule_of(e: &Eligibility) -> &str {
        match e {
            Eligibility::Rejected { rule, .. } => rule,
            Eligibility::Eligible { .. } => "",
        }
    }

    // ── The signature gate ───────────────────────────────────────────────────

    #[test]
    fn calib_sig_key_matches_the_documented_format() {
        assert_eq!(sig().to_key(), "1|1x1|g100|o30|6248x4176|");
        let unknown = CalibSignature {
            gain: None,
            offset_adu: None,
            ..sig()
        };
        assert_eq!(unknown.to_key(), "1|1x1|g-1|o-1|6248x4176|");
    }

    #[test]
    fn gain_mismatch_is_a_hard_rejection_for_both_types() {
        let class = cooled_class();
        let mut c = candidate();
        c.signature.gain = Some(120);
        for kind in MasterType::ALL {
            let r = rank(&class, vec![c.clone()], kind, &MatchConfig::default());
            assert!(
                !r[0].eligibility.is_eligible(),
                "{kind} accepted a gain mismatch"
            );
        }
    }

    #[test]
    fn binning_and_readout_mode_mismatches_are_rejected() {
        let class = cooled_class();
        let cfg = MatchConfig::default();

        let mut c = candidate();
        c.signature.bin_x = 2;
        c.signature.bin_y = 2;
        assert_eq!(rule_of(&score_dark(&class, &c, &cfg)), "signature");

        let mut c = candidate();
        c.signature.readout_mode = Some("High Gain".into());
        let e = score_dark(&class, &c, &cfg);
        assert!(!e.is_eligible());
        assert!(why(&e).contains("readout mode"), "{}", why(&e));
    }

    // ── Bias ─────────────────────────────────────────────────────────────────

    #[test]
    fn a_perfect_master_bias_scores_zero() {
        let e = score_bias(&cooled_class(), &candidate(), &MatchConfig::default());
        assert_eq!(e.score(), Some(0.0), "{e:?}");
    }

    #[test]
    fn bias_ignores_exposure_entirely() {
        let mut c = candidate();
        c.exposure_s = Some(0.001);
        let e = score_bias(&cooled_class(), &c, &MatchConfig::default());
        assert!(e.is_eligible());
    }

    #[test]
    fn a_year_old_bias_is_still_eligible_but_penalised() {
        let mut c = candidate();
        c.obs_day = 1000.0 - 365.0;
        let e = score_bias(&cooled_class(), &c, &MatchConfig::default());
        assert!(e.is_eligible(), "bias should have no hard age limit");
        assert!(e.score().unwrap() > 0.0);
    }

    #[test]
    fn a_thin_bias_set_is_penalised() {
        let mut c = candidate();
        c.frame_count = Some(5);
        let thin = score_bias(&cooled_class(), &c, &MatchConfig::default())
            .score()
            .unwrap();
        let full = score_bias(&cooled_class(), &candidate(), &MatchConfig::default())
            .score()
            .unwrap();
        assert!(thin > full);
    }

    #[test]
    fn an_unknown_frame_count_is_not_assumed_to_be_plenty() {
        let mut c = candidate();
        c.frame_count = None;
        let e = score_bias(&cooled_class(), &c, &MatchConfig::default());
        assert!(e.is_eligible());
        assert!(e.score().unwrap() > 0.0);
    }

    // ── Dark: cooled ─────────────────────────────────────────────────────────

    /// The point of the shared library: a cooled camera's dark from another
    /// night is exactly as good as one from tonight, short of the age limit.
    #[test]
    fn a_cooled_dark_from_another_night_is_reused() {
        let class = cooled_class();
        let mut c = candidate();
        c.obs_day = 1000.0 - 60.0;
        let e = score_dark(&class, &c, &MatchConfig::default());
        assert!(e.is_eligible(), "{}", why(&e));
    }

    #[test]
    fn a_cooled_dark_within_tolerance_is_accepted_and_penalised_proportionally() {
        let class = cooled_class();
        let mut c = candidate();
        c.set_temp_c = Some(-10.5);
        let e = score_dark(&class, &c, &MatchConfig::default());
        assert!(e.is_eligible());
        let s = e.score().unwrap();
        assert!((s - 3.0).abs() < 1e-9, "expected 6*0.5, got {s}");
    }

    #[test]
    fn a_cooled_dark_beyond_temperature_tolerance_is_rejected_with_the_numbers() {
        let class = cooled_class();
        let mut c = candidate();
        c.set_temp_c = Some(-5.0);
        let e = score_dark(&class, &c, &MatchConfig::default());
        assert!(!e.is_eligible());
        let w = why(&e);
        assert!(w.contains("-5.0"), "{w}");
        assert!(w.contains("-10.0"), "{w}");
    }

    #[test]
    fn a_derived_setpoint_on_either_side_gets_a_wider_tolerance() {
        let cfg = MatchConfig::default();
        let mut class = cooled_class();
        let mut c = candidate();
        c.set_temp_c = Some(-11.5); // 1.5 deg away

        // With a real SET-TEMP card on both sides, 1.5 deg is out of bounds.
        assert!(!score_dark(&class, &c, &cfg).is_eligible());
        // Derived from CCD-TEMP on the light, the tolerance widens to 2.0.
        class.temp_is_setpoint = false;
        assert!(score_dark(&class, &c, &cfg).is_eligible());
        // And the same when it is the master that only had CCD-TEMP.
        class.temp_is_setpoint = true;
        c.temp_is_setpoint = false;
        assert!(score_dark(&class, &c, &cfg).is_eligible());
    }

    #[test]
    fn a_cooled_dark_with_no_temperature_is_rejected_rather_than_guessed() {
        let class = cooled_class();
        let mut c = candidate();
        c.set_temp_c = None;
        assert!(!score_dark(&class, &c, &MatchConfig::default()).is_eligible());
    }

    #[test]
    fn dark_age_limit_is_enforced_and_per_camera_overridable() {
        let mut class = cooled_class();
        let mut c = candidate();
        c.obs_day = 1000.0 - 400.0;
        let e = score_dark(&class, &c, &MatchConfig::default());
        assert!(!e.is_eligible());
        assert!(why(&e).contains("400 days"), "{}", why(&e));

        class.camera_dark_max_age_days = Some(500.0);
        assert!(score_dark(&class, &c, &MatchConfig::default()).is_eligible());
    }

    // ── Dark: uncooled ───────────────────────────────────────────────────────

    #[test]
    fn an_uncooled_dark_at_the_same_sensor_temperature_is_accepted() {
        let class = uncooled_class();
        let mut c = candidate();
        c.set_temp_c = None;
        c.ccd_temp_c = Some(12.0);
        let e = score_dark(&class, &c, &MatchConfig::default());
        assert_eq!(e.score(), Some(0.0), "{e:?}");
    }

    #[test]
    fn an_uncooled_dark_with_drifting_sensor_temperature_is_rejected() {
        let mut class = uncooled_class();
        class.ccd_temp_c = Some(20.0);
        let mut c = candidate();
        c.ccd_temp_c = Some(5.0);
        let e = score_dark(&class, &c, &MatchConfig::default());
        assert!(!e.is_eligible());
        assert!(why(&e).contains("15.0"), "{}", why(&e));
    }

    /// With no session rule left, an unknown temperature is the one thing that
    /// could let a summer dark score perfectly on a winter light. It must cost.
    #[test]
    fn an_uncooled_master_without_a_temperature_is_penalised_not_scored_perfect() {
        let class = uncooled_class();
        let mut c = candidate();
        c.ccd_temp_c = None;
        let e = score_dark(&class, &c, &MatchConfig::default());
        assert!(e.is_eligible());
        assert!(e.score().unwrap() >= UNKNOWN_TEMP_PENALTY, "{e:?}");

        let mut known = candidate();
        known.id = 2;
        known.ccd_temp_c = Some(13.0);
        let ranked = rank(&class, vec![c, known], MasterType::Dark, &MatchConfig::default());
        assert_eq!(ranked[0].candidate.id, 2);
    }

    // ── Dark: exposure ───────────────────────────────────────────────────────

    #[test]
    fn a_non_scalable_dark_must_match_exposure() {
        let class = cooled_class();
        let mut c = candidate();
        c.exposure_s = Some(180.0);
        let e = score_dark(&class, &c, &MatchConfig::default());
        assert!(!e.is_eligible());
        let w = why(&e);
        assert!(w.contains("180") && w.contains("300"), "{w}");
    }

    #[test]
    fn a_two_percent_exposure_difference_is_tolerated() {
        let class = cooled_class();
        let mut c = candidate();
        c.exposure_s = Some(299.0);
        assert!(score_dark(&class, &c, &MatchConfig::default()).is_eligible());
    }

    #[test]
    fn a_bias_subtracted_master_can_be_scaled() {
        let class = cooled_class();
        let mut c = candidate();
        c.exposure_s = Some(180.0);
        c.is_scalable = true;
        let e = score_dark(&class, &c, &MatchConfig::default());
        assert!(e.is_eligible(), "{}", why(&e));
        assert!(e.score().unwrap() > 0.0, "scaling should cost something");
    }

    #[test]
    fn scaling_beyond_four_times_is_refused() {
        let class = cooled_class();
        let mut c = candidate();
        c.exposure_s = Some(30.0); // 10x stretch
        c.is_scalable = true;
        assert!(!score_dark(&class, &c, &MatchConfig::default()).is_eligible());
    }

    // ── ROI ──────────────────────────────────────────────────────────────────

    #[test]
    fn a_subframe_light_can_use_a_full_frame_dark_when_the_origin_is_known() {
        let mut class = cooled_class();
        class.signature.width_px = 2000;
        class.signature.height_px = 1000;
        class.roi = Some(Roi { x: 1000, y: 500 });

        let e = score_dark(&class, &candidate(), &MatchConfig::default());
        assert!(e.is_eligible(), "{}", why(&e));
        match &e {
            Eligibility::Eligible { rules, .. } => {
                let crop = rules.iter().find(|r| r.name == "crop").expect("crop rule");
                assert!(crop.detail.as_ref().unwrap().contains("2000x1000"));
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_subframe_light_without_a_known_origin_is_rejected_not_guessed() {
        let mut class = cooled_class();
        class.signature.width_px = 2000;
        class.signature.height_px = 1000;
        class.roi = None;

        let e = score_dark(&class, &candidate(), &MatchConfig::default());
        assert!(!e.is_eligible());
        assert!(why(&e).contains("subframe origin"), "{}", why(&e));
    }

    #[test]
    fn a_subframe_that_overruns_the_master_is_rejected() {
        let mut class = cooled_class();
        class.signature.width_px = 2000;
        class.signature.height_px = 1000;
        class.roi = Some(Roi { x: 6000, y: 500 }); // 6000 + 2000 > 6248

        assert!(!score_dark(&class, &candidate(), &MatchConfig::default()).is_eligible());
    }

    // ── Ranking ──────────────────────────────────────────────────────────────

    #[test]
    fn a_closer_temperature_outranks_a_bigger_frame_count() {
        let class = cooled_class();
        let mut far = candidate();
        far.id = 2;
        far.set_temp_c = Some(-10.9);
        far.frame_count = Some(100);

        let ranked = rank(
            &class,
            vec![far, candidate()],
            MasterType::Dark,
            &MatchConfig::default(),
        );
        assert_eq!(ranked[0].candidate.id, 1);
    }

    #[test]
    fn rejected_candidates_sort_last_but_are_retained_for_explanation() {
        let class = cooled_class();
        let mut bad = candidate();
        bad.id = 2;
        bad.exposure_s = Some(60.0);

        let ranked = rank(
            &class,
            vec![bad, candidate()],
            MasterType::Dark,
            &MatchConfig::default(),
        );
        assert_eq!(ranked.len(), 2);
        assert!(ranked[0].eligibility.is_eligible());
        assert!(!ranked[1].eligibility.is_eligible());
    }

    #[test]
    fn when_nothing_matches_the_nearest_miss_comes_first() {
        let class = cooled_class();
        let mut near = candidate();
        near.id = 1;
        near.exposure_s = Some(240.0);
        near.obs_day = 999.0;
        let mut far = candidate();
        far.id = 2;
        far.exposure_s = Some(60.0);
        far.obs_day = 800.0;

        let ranked = rank(
            &class,
            vec![far, near],
            MasterType::Dark,
            &MatchConfig::default(),
        );
        assert!(ranked.iter().all(|r| !r.eligibility.is_eligible()));
        assert_eq!(ranked[0].candidate.id, 1);
    }

    #[test]
    fn ranking_is_deterministic_regardless_of_input_order() {
        let class = cooled_class();
        let mut a = candidate();
        a.id = 7;
        let mut b = candidate();
        b.id = 3;

        let cfg = MatchConfig::default();
        let forward = rank(&class, vec![a.clone(), b.clone()], MasterType::Dark, &cfg);
        let backward = rank(&class, vec![b, a], MasterType::Dark, &cfg);
        let ids: Vec<i64> = forward.iter().map(|s| s.candidate.id).collect();
        let ids2: Vec<i64> = backward.iter().map(|s| s.candidate.id).collect();
        assert_eq!(ids, ids2);
        assert_eq!(ids, vec![3, 7], "ties break on the lower id");
    }

    // ── Wire shape ───────────────────────────────────────────────────────────

    fn master_ref(id: i64) -> MasterRef {
        MasterRef {
            id,
            master_type: MasterType::Dark,
            name: None,
            exposure_s: Some(300.0),
            set_temp_c: Some(-10.0),
            ccd_temp_c: None,
            frame_count: Some(30),
            is_scalable: false,
            obs_start_utc: None,
            file_size: 1,
        }
    }

    #[test]
    fn a_ranked_list_folds_into_best_alternatives_and_near_misses() {
        let class = cooled_class();
        let mut b = candidate();
        b.id = 2;
        b.set_temp_c = Some(-10.5);
        let mut bad = candidate();
        bad.id = 3;
        bad.exposure_s = Some(60.0);
        let ranked = rank(
            &class,
            vec![bad, b, candidate()],
            MasterType::Dark,
            &MatchConfig::default(),
        );
        let s = RoleSuggestion::from_ranked(ranked, 5, |id| Some(master_ref(id)));
        assert_eq!(s.best.as_ref().unwrap().master.id, 1);
        assert_eq!(s.alternatives.len(), 1);
        assert_eq!(s.near_misses.len(), 1);
        assert_eq!(s.near_misses[0].rule, "exposure");
    }

    #[test]
    fn suggestions_survive_a_json_round_trip() {
        let ranked = rank(
            &cooled_class(),
            vec![candidate()],
            MasterType::Dark,
            &MatchConfig::default(),
        );
        let resp = SuggestResponse {
            classes: vec![ClassSuggestion {
                class: LightClass {
                    camera_id: 1,
                    camera_name: "ZWO ASI2600MM Pro".into(),
                    camera_is_cooled: true,
                    gain: Some(100),
                    offset_adu: Some(30),
                    bin_x: 1,
                    bin_y: 1,
                    width_px: 6248,
                    height_px: 4176,
                    readout_mode: None,
                    exposure_s: 300.0,
                    set_temp_c: Some(-10.0),
                    ccd_temp_c: None,
                    temp_is_setpoint: true,
                    first_obs_utc: None,
                    light_count: 3,
                    total_exposure_s: 900.0,
                },
                bias: RoleSuggestion::default(),
                dark: RoleSuggestion::from_ranked(ranked, 3, |id| Some(master_ref(id))),
            }],
        };
        let json = serde_json::to_string(&resp).unwrap();
        let back: SuggestResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(back, resp);
    }
}
