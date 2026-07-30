//! Deciding which bias, dark and flat apply to a given light frame.
//!
//! The rules live here as pure functions rather than in SQL for three reasons:
//! they need to be exhaustively unit-testable without a database, they need to
//! produce an *explanation* the UI can render (both for matches and for
//! rejections), and they need to be versionable — bumping [`MATCHER_VERSION`]
//! re-runs matching without a schema migration.
//!
//! The database's job is only the indexable part: fetch candidates whose
//! calibration signature is equal. Everything judgemental happens here.
//!
//! # Scoring convention
//!
//! Score is a **sum of penalties, lower is better**, and 0 is a perfect match
//! (a master built from the same session with identical parameters). This is the
//! opposite of the usual "higher is better" and is chosen deliberately: penalties
//! compose additively without needing a normalisation constant, and a new rule
//! can be added without rebalancing the existing ones.

use serde::{Deserialize, Serialize};

/// Bumping this re-runs matching for every non-pinned assignment.
pub const MATCHER_VERSION: i64 = 1;

/// The identity a light and its calibration frames must share exactly.
///
/// In the database this is one stored, indexed TEXT column, so the hard
/// eligibility test is a single equality rather than six comparisons. It is
/// reproduced here as a struct so the matcher can explain *which* component
/// differed when a candidate is rejected.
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
    /// column in the schema exactly. `-1` stands in for NULL so that two frames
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

/// Where a candidate's pixels live: a pre-built master file, or the raw set of
/// frames it would be built from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CandidateKind {
    Master,
    Group,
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
/// Bucketing into classes is what keeps matching cheap: a session of 300 lights
/// on one target through one filter is a single class, so it costs one candidate
/// query per role instead of 900.
#[derive(Debug, Clone)]
pub struct CalibClass {
    pub signature: CalibSignature,
    /// Set only when the lights are a cropped readout whose origin is known.
    pub roi: Option<Roi>,
    pub exposure_s: f64,
    pub set_temp_c: Option<f64>,
    pub ccd_temp_c: Option<f64>,
    /// True when the temperature came from a real `SET-TEMP` card. A setpoint
    /// derived by rounding `CCD-TEMP` gets a widened tolerance.
    pub temp_is_setpoint: bool,
    pub optical_train_id: Option<i64>,
    pub filter_id: Option<i64>,
    pub session_id: Option<i64>,
    /// Mosaic panel these lights belong to, when they are part of a mosaic.
    pub panel_id: Option<i64>,
    /// Julian-day-style decimal days, so age arithmetic is a subtraction.
    pub obs_day: f64,
    pub rotation_deg: Option<f64>,
    /// Which temperature a dark is matched on. A cooled camera holds a commanded
    /// setpoint, so its darks are compared on `SET-TEMP` and carry an age limit;
    /// an uncooled one tracks ambient, so the measured `CCD-TEMP` is all there is
    /// to compare. It no longer decides *reuse* — [`check_session`] refuses
    /// another session's darks either way.
    pub camera_is_cooled: bool,
    pub camera_has_amp_glow: bool,
    /// Per-camera override of the global dark age limit.
    pub camera_dark_max_age_days: Option<f64>,
}

/// One candidate master or raw group, with the fields the rules compare.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: i64,
    pub kind: CandidateKind,
    pub signature: CalibSignature,
    pub roi: Option<Roi>,
    pub exposure_s: Option<f64>,
    pub set_temp_c: Option<f64>,
    pub ccd_temp_c: Option<f64>,
    pub optical_train_id: Option<i64>,
    pub filter_id: Option<i64>,
    pub session_id: Option<i64>,
    /// Mosaic panel this set was shot for, when the capture recorded one.
    pub panel_id: Option<i64>,
    pub obs_day: f64,
    pub frame_count: i64,
    pub rotation_deg: Option<f64>,
    /// A bias-subtracted master dark can be scaled to a different exposure. One
    /// that still contains the bias pedestal cannot — scaling would scale the
    /// pedestal too. Raw groups are never scalable.
    pub is_scalable: bool,
    /// Mean ADU of a flat, used to spot under- and over-exposed flat sets.
    pub mean_level_adu: Option<f64>,
    /// Full-well capacity, for judging that mean level. None disables the check.
    pub full_well_adu: Option<f64>,
    /// Explicit validity window set by the user on a master, which overrides the
    /// age heuristic in both directions.
    pub valid_from_day: Option<f64>,
    pub valid_until_day: Option<f64>,
}

/// A single scoring rule's contribution, kept so the UI can show its work.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    pub name: &'static str,
    /// The measured difference this penalty was computed from, when there is one.
    pub delta: Option<f64>,
    pub penalty: f64,
    pub detail: Option<String>,
}

impl Rule {
    fn with_delta(name: &'static str, delta: f64, penalty: f64) -> Self {
        Rule {
            name,
            delta: Some(delta),
            penalty,
            detail: None,
        }
    }

    fn detailed(name: &'static str, penalty: f64, detail: impl Into<String>) -> Self {
        Rule {
            name,
            delta: None,
            penalty,
            detail: Some(detail.into()),
        }
    }
}

/// The verdict for one candidate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Eligibility {
    Eligible { score: f64, rules: Vec<Rule> },
    /// Carries the rule that rejected it and a sentence the UI can show. A
    /// missing calibration frame with a reason ("nearest dark is 300 s, yours is
    /// 180 s") is far more actionable than an empty list.
    Rejected {
        rule: &'static str,
        why: String,
    },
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

    fn reject(rule: &'static str, why: impl Into<String>) -> Self {
        Eligibility::Rejected {
            rule,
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
    /// Widened tolerance when the setpoint was inferred from `CCD-TEMP` rather
    /// than read from `SET-TEMP`.
    pub dark_temp_tolerance_derived_c: f64,
    /// Uncooled cameras: how far the *actual* sensor temperature may differ.
    pub uncooled_temp_tolerance_c: f64,
    /// Default cap on how old a reusable (cooled) dark may be.
    pub dark_max_age_days: f64,
    /// Fractional exposure mismatch tolerated for a non-scalable dark.
    pub dark_exposure_tolerance: f64,
    /// Bounds on the exposure ratio for a scalable (bias-subtracted) master.
    /// Beyond these the noise scaling stops being a reasonable approximation.
    pub dark_scale_min_ratio: f64,
    pub dark_scale_max_ratio: f64,
    /// How long a flat stays valid, absent an explicit train event.
    pub flat_max_age_days: f64,
    /// Field rotation beyond which a flat's dust motes no longer line up.
    pub flat_rotation_tolerance_deg: f64,
    /// Acceptable flat exposure level, as a fraction of full well.
    pub flat_level_min_frac: f64,
    pub flat_level_max_frac: f64,
    /// Turn the session gate into a penalty, letting one session's calibration
    /// serve another's lights. Off by default, and deliberately not exposed in
    /// the UI: the sanctioned way to use another night's master is to copy it
    /// into the session that needs it. See [`check_session`].
    pub allow_cross_session_reuse: bool,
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
            flat_max_age_days: 14.0,
            flat_rotation_tolerance_deg: 2.0,
            flat_level_min_frac: 0.25,
            flat_level_max_frac: 0.70,
            allow_cross_session_reuse: false,
        }
    }
}

/// A user-declared event that invalidates flats taken on the other side of it.
///
/// This is ground truth in a way that an age heuristic never is: a flat from
/// three weeks ago is fine if nothing moved, and a flat from this morning is
/// useless if the camera was rotated since.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrainEvent {
    pub optical_train_id: i64,
    pub occurred_day: f64,
    pub kind: String,
}

impl TrainEvent {
    /// Whether this kind of event breaks flat validity. A note-only event
    /// (`other`) does not.
    pub fn invalidates_flats(&self) -> bool {
        matches!(
            self.kind.as_str(),
            "disassembled" | "cleaned" | "rotated" | "spacing_changed"
        )
    }
}

/// Penalty for preferring a pre-built master over a raw frame set. A master is
/// strictly better — already integrated, already outlier-rejected — but a raw
/// group is perfectly usable, so this is a preference, not a barrier.
const RAW_GROUP_PENALTY: f64 = 8.0;

// ── Bias ─────────────────────────────────────────────────────────────────────

/// Bias frames capture the read pedestal. They are exposure-independent by
/// definition and nearly temperature-independent, so the only hard requirement
/// is an identical calibration signature. There is deliberately **no age limit**:
/// a sensor's bias structure is stable for months to years.
pub fn score_bias(class: &CalibClass, cand: &Candidate, cfg: &MatchConfig) -> Eligibility {
    let mut rules = Vec::new();
    if let Err(e) = check_session(class, cand, cfg, &mut rules) {
        return e;
    }
    if let Err(e) = check_signature(class, cand, &mut rules) {
        return e;
    }

    push_kind_penalty(cand, &mut rules);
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
/// The cooled/uncooled split is the core rule of the whole library. A cooled
/// camera holds a commanded setpoint, so a dark shot at −10 °C in January is
/// still valid in July: the dark library is reusable. An uncooled camera tracks
/// ambient, so its darks are only trustworthy for the session they were shot in.
/// Reusing a summer dark on a winter light would over-subtract badly.
pub fn score_dark(class: &CalibClass, cand: &Candidate, cfg: &MatchConfig) -> Eligibility {
    let mut rules = Vec::new();
    if let Err(e) = check_session(class, cand, cfg, &mut rules) {
        return e;
    }
    if let Err(e) = check_signature(class, cand, &mut rules) {
        return e;
    }

    // ── Exposure ─────────────────────────────────────────────────────────────
    let cand_exp = match cand.exposure_s {
        Some(e) => e,
        None => return Eligibility::reject("exposure", "candidate has no exposure time recorded"),
    };
    let ratio = if cand_exp > 0.0 {
        class.exposure_s / cand_exp
    } else {
        return Eligibility::reject("exposure", "candidate exposure time is zero");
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
                "dark is {cand_exp:.0}s but the light is {:.0}s, and it is not bias-subtracted so it cannot be scaled",
                class.exposure_s
            ),
        );
    }

    // ── Temperature and session locality ─────────────────────────────────────
    if class.camera_is_cooled {
        let tolerance = if class.temp_is_setpoint {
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
                format!("dark is {age:.0} days old, past the {max_age:.0} day limit for this camera"),
            );
        }
        // Amp glow drifts with sensor ageing more than plain dark current does.
        let rate = if class.camera_has_amp_glow { 0.02 } else { 0.01 };
        if age > 0.0 {
            rules.push(Rule::with_delta("age", age, rate * age));
        }
    } else {
        // Uncooled darks used to need a session check of their own here. They no
        // longer do: [`check_session`] has already refused anything from another
        // night, for every role. What is left is the temperature comparison,
        // which for an uncooled camera is the measured sensor temperature rather
        // than a setpoint it does not have.
        if let (Some(a), Some(b)) = (class.ccd_temp_c, cand.ccd_temp_c) {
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
    }

    push_kind_penalty(cand, &mut rules);
    push_thin_set_penalty(cand, 20, 0.5, &mut rules);
    eligible(rules)
}

// ── Flat ─────────────────────────────────────────────────────────────────────

/// Flat frames capture the optical path's response: vignetting and dust motes.
/// They therefore belong to the *optical train and filter*, not to the target,
/// and they stop being valid the moment anything in that path moves.
///
/// `events` should be every event for this train; the function selects the ones
/// that fall between the flat and the light.
pub fn score_flat(
    class: &CalibClass,
    cand: &Candidate,
    cfg: &MatchConfig,
    events: &[TrainEvent],
) -> Eligibility {
    let mut rules = Vec::new();
    if let Err(e) = check_session(class, cand, cfg, &mut rules) {
        return e;
    }
    if let Err(e) = check_signature(class, cand, &mut rules) {
        return e;
    }

    // ── Optical train and filter must be identical ───────────────────────────
    match (class.optical_train_id, cand.optical_train_id) {
        (Some(a), Some(b)) if a == b => {}
        _ => {
            return Eligibility::reject(
                "optical_train",
                "flats belong to the optical train they were shot through; this one is from a different train",
            );
        }
    }
    // Filter is never NULL in the schema — filterless and OSC rigs use a seeded
    // 'None' filter row — precisely so this equality test always works.
    match (class.filter_id, cand.filter_id) {
        (Some(a), Some(b)) if a == b => {}
        _ => {
            return Eligibility::reject(
                "filter",
                "flat was taken through a different filter",
            );
        }
    }

    // ── A declared train event beats any age heuristic ───────────────────────
    let (lo, hi) = if class.obs_day <= cand.obs_day {
        (class.obs_day, cand.obs_day)
    } else {
        (cand.obs_day, class.obs_day)
    };
    if let Some(train_id) = class.optical_train_id {
        if let Some(ev) = events.iter().find(|e| {
            e.optical_train_id == train_id
                && e.invalidates_flats()
                && e.occurred_day > lo
                && e.occurred_day < hi
        }) {
            return Eligibility::reject(
                "train_event",
                format!(
                    "the train was {} between this flat and this light, so the flat no longer matches the optics",
                    ev.kind.replace('_', " ")
                ),
            );
        }
    }

    // ── Rotation ─────────────────────────────────────────────────────────────
    if let (Some(a), Some(b)) = (class.rotation_deg, cand.rotation_deg) {
        let d = angular_difference(a, b);
        if d > cfg.flat_rotation_tolerance_deg {
            return Eligibility::reject(
                "rotation",
                format!(
                    "field rotation differs by {d:.1}°, so dust motes and vignetting will not line up"
                ),
            );
        }
        if d > 0.0 {
            rules.push(Rule::with_delta("rotation", d, 2.0 * d));
        }
    }

    // ── Age, unless the user set an explicit validity window ─────────────────
    let age = (class.obs_day - cand.obs_day).abs();
    let has_window = cand.valid_from_day.is_some() || cand.valid_until_day.is_some();
    if has_window {
        if let Some(from) = cand.valid_from_day {
            if class.obs_day < from {
                return Eligibility::reject(
                    "valid_window",
                    "the light predates this flat's declared validity window",
                );
            }
        }
        if let Some(until) = cand.valid_until_day {
            if class.obs_day > until {
                return Eligibility::reject(
                    "valid_window",
                    "the light is past this flat's declared validity window",
                );
            }
        }
    } else if age > cfg.flat_max_age_days {
        return Eligibility::reject(
            "age",
            format!(
                "flat is {age:.0} days from this light, past the {:.0} day limit (record a train event or set a validity window if the optics have not moved)",
                cfg.flat_max_age_days
            ),
        );
    }

    // ── Mosaic panel ─────────────────────────────────────────────────────────
    // A strong preference, not a requirement. A flat set describes the optical
    // train, so unless the camera moved between panels — which the rotation rule
    // above already catches — one set is usable across all of them. Refusing to
    // calibrate a panel whose own flats were never shot would be worse than
    // using a neighbour's and saying so. A flat with no panel recorded is a
    // general flat and costs nothing.
    if let (Some(light_panel), Some(flat_panel)) = (class.panel_id, cand.panel_id) {
        if light_panel != flat_panel {
            rules.push(Rule::detailed(
                "different_panel",
                12.0,
                "shot for a different mosaic panel",
            ));
        }
    }

    // A flat from another session is refused by [`check_session`] rather than
    // penalised here, and within the session direction does not matter: flats
    // shot at dawn after a night's lights are exactly as good as dusk flats.

    // ── Exposure level sanity ────────────────────────────────────────────────
    if let (Some(level), Some(full_well)) = (cand.mean_level_adu, cand.full_well_adu) {
        if full_well > 0.0 {
            let frac = level / full_well;
            if frac < cfg.flat_level_min_frac || frac > cfg.flat_level_max_frac {
                rules.push(Rule::detailed(
                    "flat_level",
                    15.0,
                    format!(
                        "flat sits at {:.0}% of full well, outside the {:.0}–{:.0}% sweet spot",
                        frac * 100.0,
                        cfg.flat_level_min_frac * 100.0,
                        cfg.flat_level_max_frac * 100.0
                    ),
                ));
            }
        }
    }

    push_kind_penalty(cand, &mut rules);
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
    role: crate::model::CalibRole,
    cfg: &MatchConfig,
    events: &[TrainEvent],
) -> Vec<ScoredCandidate> {
    use crate::model::CalibRole;

    let mut scored: Vec<ScoredCandidate> = candidates
        .into_iter()
        .map(|c| {
            let eligibility = match role {
                CalibRole::Bias => score_bias(class, &c, cfg),
                // Dark-flats obey dark physics, just measured against the flat's
                // own exposure and temperature.
                CalibRole::Dark | CalibRole::DarkFlat => score_dark(class, &c, cfg),
                CalibRole::Flat => score_flat(class, &c, cfg, events),
            };
            ScoredCandidate {
                candidate: c,
                eligibility,
            }
        })
        .collect();

    // Deterministic ordering all the way down, so repeated runs produce
    // identical assignments and a diff of the database is meaningful.
    scored.sort_by(|a, b| {
        match (a.eligibility.score(), b.eligibility.score()) {
            (Some(x), Some(y)) => x
                .partial_cmp(&y)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| kind_rank(a).cmp(&kind_rank(b)))
                .then_with(|| b.candidate.frame_count.cmp(&a.candidate.frame_count))
                .then_with(|| {
                    age_of(class, a)
                        .partial_cmp(&age_of(class, b))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.candidate.id.cmp(&b.candidate.id)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            // Among rejections, prefer the closest in time — that is the one
            // most likely to be what the user meant to use.
            (None, None) => age_of(class, a)
                .partial_cmp(&age_of(class, b))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.candidate.id.cmp(&b.candidate.id)),
        }
    });

    scored
}

fn kind_rank(s: &ScoredCandidate) -> u8 {
    match s.candidate.kind {
        CandidateKind::Master => 0,
        CandidateKind::Group => 1,
    }
}

fn age_of(class: &CalibClass, s: &ScoredCandidate) -> f64 {
    (class.obs_day - s.candidate.obs_day).abs()
}

// ── Shared rule helpers ──────────────────────────────────────────────────────

/// The hard equality gate shared by all three roles, plus the ROI exception.
///
/// A cropped light can legitimately use a full-frame calibration frame, but only
/// if we know *where* the crop sits — otherwise we would be subtracting the
/// wrong pixels, which is worse than subtracting nothing.
/// Session locality: a calibration frame serves the session it was shot in, and
/// no other.
///
/// This is a hard gate for every role, checked before any physics. The library is
/// session-owned — each night's bias, darks and flats belong to that night, and
/// the way to use one night's master for another night is to **copy** it into
/// that session, which gives the second session its own master with its own
/// provenance. So a candidate from elsewhere is not scored, it is refused; there
/// is no penalty large enough to express "this is somebody else's frame".
///
/// A candidate with no session at all is refused for the same reason: after the
/// `0011` migration nothing in the pipeline produces one, so it is either a
/// pre-migration leftover or a master whose session was deleted, and in both
/// cases guessing that it belongs here is worse than saying it does not.
///
/// [`MatchConfig::allow_cross_session_reuse`] turns the gate into a penalty
/// instead, for a library that would rather keep the old sharing behaviour. It is
/// off by default and nothing in the UI sets it.
fn check_session(
    class: &CalibClass,
    cand: &Candidate,
    cfg: &MatchConfig,
    rules: &mut Vec<Rule>,
) -> Result<(), Eligibility> {
    if let (Some(a), Some(b)) = (class.session_id, cand.session_id) {
        if a == b {
            return Ok(());
        }
    }
    if !cfg.allow_cross_session_reuse {
        return Err(Eligibility::reject(
            "session",
            match cand.session_id {
                Some(_) => "this belongs to another session — copy it into this session to use it",
                None => "this belongs to no session, so nothing can be calibrated with it",
            },
        ));
    }
    // Sharing was explicitly re-enabled: cost it by how far apart the nights are,
    // which is the only thing that makes one night's calibration less like
    // another's.
    let age = (class.obs_day - cand.obs_day).abs();
    rules.push(Rule::with_delta(
        "different_session",
        age,
        10.0 + 1.5 * age,
    ));
    Ok(())
}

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
                    "frame is {}x{} but the calibration frame is {}x{}, and this light records no subframe origin so the calibration frame cannot be cropped to fit",
                    class.signature.width_px,
                    class.signature.height_px,
                    cand.signature.width_px,
                    cand.signature.height_px
                ),
            ));
        }
    };

    // The candidate must be the larger frame, and must fully contain the crop.
    let fits = cand.roi.is_none()
        && roi.x + class.signature.width_px <= cand.signature.width_px
        && roi.y + class.signature.height_px <= cand.signature.height_px;

    if !fits {
        return Err(Eligibility::reject(
            "dimensions",
            format!(
                "this light's {}x{} subframe at ({}, {}) does not fit inside the calibration frame's {}x{}",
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
            "calibration frame must be cropped to {}x{} at ({}, {}) before use",
            class.signature.width_px, class.signature.height_px, roi.x, roi.y
        ),
    ));
    Ok(())
}

fn push_kind_penalty(cand: &Candidate, rules: &mut Vec<Rule>) {
    if cand.kind == CandidateKind::Group {
        rules.push(Rule::detailed(
            "raw_group",
            RAW_GROUP_PENALTY,
            "no master built yet; these are the raw frames",
        ));
    }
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

/// Penalise sets with too few frames: the residual noise a master leaves behind
/// scales as 1/sqrt(n), so a 5-frame master is meaningfully worse than a 30.
fn push_thin_set_penalty(cand: &Candidate, ideal: i64, per_frame: f64, rules: &mut Vec<Rule>) {
    let missing = (ideal - cand.frame_count).max(0);
    if missing > 0 {
        rules.push(Rule::detailed(
            "thin_set",
            missing as f64 * per_frame,
            format!("built from {} frames; {ideal} would be better", cand.frame_count),
        ));
    }
}

fn eligible(rules: Vec<Rule>) -> Eligibility {
    let score = rules.iter().map(|r| r.penalty).sum();
    Eligibility::Eligible { score, rules }
}

/// Smallest angle between two position angles, accounting for wraparound.
fn angular_difference(a: f64, b: f64) -> f64 {
    let d = (a - b).rem_euclid(360.0);
    if d > 180.0 { 360.0 - d } else { d }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CalibRole;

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
            optical_train_id: Some(1),
            filter_id: Some(2),
            session_id: Some(10),
            panel_id: None,
            obs_day: 1000.0,
            rotation_deg: Some(45.0),
            camera_is_cooled: true,
            camera_has_amp_glow: false,
            camera_dark_max_age_days: None,
        }
    }

    fn candidate() -> Candidate {
        Candidate {
            id: 1,
            kind: CandidateKind::Master,
            signature: sig(),
            roi: None,
            exposure_s: Some(300.0),
            set_temp_c: Some(-10.0),
            ccd_temp_c: Some(-10.0),
            optical_train_id: Some(1),
            filter_id: Some(2),
            session_id: Some(10),
            panel_id: None,
            obs_day: 1000.0,
            frame_count: 30,
            rotation_deg: Some(45.0),
            is_scalable: false,
            mean_level_adu: None,
            full_well_adu: None,
            valid_from_day: None,
            valid_until_day: None,
        }
    }

    fn why(e: &Eligibility) -> String {
        match e {
            Eligibility::Rejected { why, .. } => why.clone(),
            Eligibility::Eligible { .. } => "eligible".into(),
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
    fn gain_mismatch_is_a_hard_rejection_for_every_role() {
        let class = cooled_class();
        let mut c = candidate();
        c.signature.gain = Some(120);
        for role in CalibRole::ALL {
            let r = rank(&class, vec![c.clone()], role, &MatchConfig::default(), &[]);
            assert!(
                !r[0].eligibility.is_eligible(),
                "{role} accepted a gain mismatch"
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
        assert!(matches!(
            score_dark(&class, &c, &cfg),
            Eligibility::Rejected { rule: "signature", .. }
        ));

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
        c.frame_count = 5;
        let thin = score_bias(&cooled_class(), &c, &MatchConfig::default())
            .score()
            .unwrap();
        let full = score_bias(&cooled_class(), &candidate(), &MatchConfig::default())
            .score()
            .unwrap();
        assert!(thin > full);
    }

    // ── Dark: the cooled/uncooled rule ───────────────────────────────────────

    /// A cooled camera's darks used to be reusable across nights — that was the
    /// dark library. The library is session-owned now, so the same setpoint on a
    /// different night is refused, and the rejection has to say what to do about
    /// it rather than just "no".
    #[test]
    fn a_cooled_dark_from_another_session_is_refused_and_says_how_to_use_it() {
        let class = cooled_class();
        let mut c = candidate();
        c.session_id = Some(999);
        c.obs_day = 1000.0 - 60.0;
        let e = score_dark(&class, &c, &MatchConfig::default());
        assert!(!e.is_eligible(), "{}", why(&e));
        assert!(why(&e).contains("copy it into this session"), "{}", why(&e));
    }

    /// The gate is not about cooling, exposure or age: it applies to every role,
    /// so a bias and a flat from another session are refused on the same grounds
    /// as a dark.
    #[test]
    fn every_role_refuses_a_candidate_from_another_session() {
        let class = cooled_class();
        let mut c = candidate();
        c.session_id = Some(999);
        let cfg = MatchConfig::default();
        for e in [
            score_bias(&class, &c, &cfg),
            score_dark(&class, &c, &cfg),
            score_flat(&class, &c, &cfg, &[]),
        ] {
            assert!(!e.is_eligible(), "{}", why(&e));
            assert!(why(&e).contains("another session"), "{}", why(&e));
        }
    }

    /// A candidate with no session at all is the pre-migration leftover, or a
    /// master whose session was deleted. Refused rather than treated as global.
    #[test]
    fn a_candidate_belonging_to_no_session_is_refused() {
        let class = cooled_class();
        let mut c = candidate();
        c.session_id = None;
        let e = score_dark(&class, &c, &MatchConfig::default());
        assert!(!e.is_eligible());
        assert!(why(&e).contains("no session"), "{}", why(&e));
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
    fn a_derived_setpoint_gets_a_wider_tolerance() {
        let cfg = MatchConfig::default();
        let mut class = cooled_class();
        let mut c = candidate();
        c.set_temp_c = Some(-11.5); // 1.5 deg away

        // With a real SET-TEMP card, 1.5 deg is out of bounds.
        assert!(!score_dark(&class, &c, &cfg).is_eligible());
        // Derived from CCD-TEMP, the tolerance widens to 2.0.
        class.temp_is_setpoint = false;
        assert!(score_dark(&class, &c, &cfg).is_eligible());
    }

    #[test]
    fn an_uncooled_dark_from_another_session_is_rejected() {
        // This is the rule that stops a July dark being subtracted from a
        // January light on a camera with no cooler. It is now the same rule that
        // applies to a cooled camera, so the reason no longer mentions cooling.
        let mut class = cooled_class();
        class.camera_is_cooled = false;
        let mut c = candidate();
        c.session_id = Some(999);

        let e = score_dark(&class, &c, &MatchConfig::default());
        assert!(!e.is_eligible());
        assert!(why(&e).contains("another session"), "{}", why(&e));
    }

    #[test]
    fn an_uncooled_dark_from_the_same_session_is_accepted() {
        let mut class = cooled_class();
        class.camera_is_cooled = false;
        class.set_temp_c = None;
        let mut c = candidate();
        c.set_temp_c = None;
        let e = score_dark(&class, &c, &MatchConfig::default());
        assert!(e.is_eligible(), "{}", why(&e));
    }

    #[test]
    fn an_uncooled_dark_with_drifting_sensor_temperature_is_rejected() {
        let mut class = cooled_class();
        class.camera_is_cooled = false;
        class.ccd_temp_c = Some(20.0);
        let mut c = candidate();
        c.ccd_temp_c = Some(5.0);
        let e = score_dark(&class, &c, &MatchConfig::default());
        assert!(!e.is_eligible());
        assert!(why(&e).contains("15.0"), "{}", why(&e));
    }

    #[test]
    fn the_cross_session_escape_hatch_works_when_enabled() {
        let mut class = cooled_class();
        class.camera_is_cooled = false;
        let mut c = candidate();
        c.session_id = Some(999);
        let cfg = MatchConfig {
            allow_cross_session_reuse: true,
            ..Default::default()
        };
        assert!(score_dark(&class, &c, &cfg).is_eligible());
    }

    #[test]
    fn a_cooled_dark_with_no_temperature_is_rejected_rather_than_guessed() {
        let class = cooled_class();
        let mut c = candidate();
        c.set_temp_c = None;
        assert!(!score_dark(&class, &c, &MatchConfig::default()).is_eligible());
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

    #[test]
    fn dark_age_limit_is_enforced_and_per_camera_overridable() {
        let mut class = cooled_class();
        let mut c = candidate();
        c.obs_day = 1000.0 - 400.0;
        assert!(!score_dark(&class, &c, &MatchConfig::default()).is_eligible());

        class.camera_dark_max_age_days = Some(500.0);
        assert!(score_dark(&class, &c, &MatchConfig::default()).is_eligible());
    }

    // ── Flat ─────────────────────────────────────────────────────────────────

    #[test]
    fn a_flat_from_a_different_train_is_rejected() {
        let class = cooled_class();
        let mut c = candidate();
        c.optical_train_id = Some(2);
        let e = score_flat(&class, &c, &MatchConfig::default(), &[]);
        assert!(!e.is_eligible());
        assert!(why(&e).contains("different train"), "{}", why(&e));
    }

    #[test]
    fn a_flat_through_a_different_filter_is_rejected() {
        let class = cooled_class();
        let mut c = candidate();
        c.filter_id = Some(3);
        assert!(!score_flat(&class, &c, &MatchConfig::default(), &[]).is_eligible());
    }

    #[test]
    fn an_intervening_train_event_invalidates_a_flat() {
        // The strongest available signal: the user said they took the train
        // apart, so nothing shot before it can describe the optics now.
        let class = cooled_class();
        let mut c = candidate();
        c.obs_day = 995.0;
        let events = vec![TrainEvent {
            optical_train_id: 1,
            occurred_day: 997.0,
            kind: "disassembled".into(),
        }];
        let e = score_flat(&class, &c, &MatchConfig::default(), &events);
        assert!(!e.is_eligible());
        assert!(why(&e).contains("disassembled"), "{}", why(&e));
    }

    #[test]
    fn an_event_outside_the_interval_does_not_invalidate() {
        let class = cooled_class();
        let mut c = candidate();
        c.obs_day = 995.0;
        let events = vec![
            TrainEvent {
                optical_train_id: 1,
                occurred_day: 990.0, // before both
                kind: "cleaned".into(),
            },
            TrainEvent {
                optical_train_id: 1,
                occurred_day: 1010.0, // after both
                kind: "rotated".into(),
            },
            TrainEvent {
                optical_train_id: 2, // different train
                occurred_day: 997.0,
                kind: "disassembled".into(),
            },
            TrainEvent {
                optical_train_id: 1,
                occurred_day: 997.0,
                kind: "other".into(), // a note, not a disturbance
            },
        ];
        let e = score_flat(&class, &c, &MatchConfig::default(), &events);
        assert!(e.is_eligible(), "{}", why(&e));
    }

    #[test]
    fn a_rotated_flat_is_rejected() {
        let class = cooled_class();
        let mut c = candidate();
        c.rotation_deg = Some(60.0);
        let e = score_flat(&class, &c, &MatchConfig::default(), &[]);
        assert!(!e.is_eligible());
        assert!(why(&e).contains("dust motes"), "{}", why(&e));
    }

    #[test]
    fn rotation_comparison_wraps_around_360() {
        // 359 deg and 1 deg are 2 deg apart, not 358.
        assert!((angular_difference(359.0, 1.0) - 2.0).abs() < 1e-9);
        assert!((angular_difference(1.0, 359.0) - 2.0).abs() < 1e-9);
        assert!((angular_difference(10.0, 350.0) - 20.0).abs() < 1e-9);

        let class = cooled_class();
        let mut c = candidate();
        let mut class2 = class.clone();
        class2.rotation_deg = Some(359.5);
        c.rotation_deg = Some(0.5);
        assert!(score_flat(&class2, &c, &MatchConfig::default(), &[]).is_eligible());
    }

    #[test]
    fn an_old_flat_is_rejected_unless_a_validity_window_says_otherwise() {
        let class = cooled_class();
        let mut c = candidate();
        // Age within the session, not a flat from another one: cross-session is a
        // refusal now, and would mask the age rule this test is about.
        c.obs_day = 1000.0 - 30.0;
        assert!(!score_flat(&class, &c, &MatchConfig::default(), &[]).is_eligible());

        c.valid_from_day = Some(900.0);
        c.valid_until_day = Some(1100.0);
        let e = score_flat(&class, &c, &MatchConfig::default(), &[]);
        assert!(e.is_eligible(), "{}", why(&e));
    }

    #[test]
    fn dawn_flats_are_as_good_as_dusk_flats() {
        // Same session, flat taken *after* the lights. Direction must not matter.
        let class = cooled_class();
        let mut c = candidate();
        c.obs_day = 1000.3;
        let after = score_flat(&class, &c, &MatchConfig::default(), &[]);
        c.obs_day = 999.7;
        let before = score_flat(&class, &c, &MatchConfig::default(), &[]);
        assert_eq!(after.score(), before.score());
    }

    #[test]
    fn a_flat_from_the_same_panel_is_preferred_over_one_from_another() {
        let mut class = cooled_class();
        class.panel_id = Some(2);

        let mut same = candidate();
        same.id = 1;
        same.panel_id = Some(2);
        let mut other = candidate();
        other.id = 2;
        other.panel_id = Some(1);

        let ranked = rank(
            &class,
            vec![other, same],
            CalibRole::Flat,
            &MatchConfig::default(),
            &[],
        );
        assert_eq!(ranked[0].candidate.id, 1);
        // The other panel's flats stay usable — they are just second choice.
        assert!(ranked[1].eligibility.is_eligible());
        match &ranked[1].eligibility {
            Eligibility::Eligible { rules, .. } => {
                assert!(rules.iter().any(|r| r.name == "different_panel"));
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_flat_with_no_panel_recorded_is_a_general_flat() {
        // Most people shoot one flat set for the whole mosaic. That must not be
        // penalised against a light that does know its panel.
        let mut class = cooled_class();
        class.panel_id = Some(2);
        let c = candidate(); // panel_id: None
        let e = score_flat(&class, &c, &MatchConfig::default(), &[]);
        assert_eq!(e.score(), Some(0.0), "{e:?}");
    }

    #[test]
    fn a_badly_exposed_flat_is_penalised_but_still_usable() {
        let class = cooled_class();
        let mut c = candidate();
        c.mean_level_adu = Some(3000.0);
        c.full_well_adu = Some(65535.0); // ~5% of full well
        let e = score_flat(&class, &c, &MatchConfig::default(), &[]);
        assert!(e.is_eligible());
        assert!(e.score().unwrap() >= 15.0);
        match &e {
            Eligibility::Eligible { rules, .. } => {
                assert!(rules.iter().any(|r| r.name == "flat_level"));
            }
            _ => unreachable!(),
        }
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
        // Subtracting a full-frame dark at the wrong offset is worse than not
        // calibrating at all, so this must never be a silent best-effort.
        let mut class = cooled_class();
        class.signature.width_px = 2000;
        class.signature.height_px = 1000;
        class.roi = None;

        let e = score_dark(&class, &candidate(), &MatchConfig::default());
        assert!(!e.is_eligible());
        assert!(why(&e).contains("subframe origin"), "{}", why(&e));
    }

    #[test]
    fn a_subframe_that_overruns_the_calibration_frame_is_rejected() {
        let mut class = cooled_class();
        class.signature.width_px = 2000;
        class.signature.height_px = 1000;
        class.roi = Some(Roi { x: 6000, y: 500 }); // 6000 + 2000 > 6248

        assert!(!score_dark(&class, &candidate(), &MatchConfig::default()).is_eligible());
    }

    // ── Ranking ──────────────────────────────────────────────────────────────

    #[test]
    fn masters_outrank_raw_groups_at_equal_quality() {
        let class = cooled_class();
        let group = Candidate {
            id: 2,
            kind: CandidateKind::Group,
            ..candidate()
        };
        let ranked = rank(
            &class,
            vec![group, candidate()],
            CalibRole::Dark,
            &MatchConfig::default(),
            &[],
        );
        assert_eq!(ranked[0].candidate.kind, CandidateKind::Master);
    }

    #[test]
    fn a_closer_temperature_outranks_a_bigger_frame_count() {
        let class = cooled_class();
        let mut far = candidate();
        far.id = 2;
        far.set_temp_c = Some(-10.9);
        far.frame_count = 100;

        let ranked = rank(
            &class,
            vec![far, candidate()],
            CalibRole::Dark,
            &MatchConfig::default(),
            &[],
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
            CalibRole::Dark,
            &MatchConfig::default(),
            &[],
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
            CalibRole::Dark,
            &MatchConfig::default(),
            &[],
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

        let forward = rank(
            &class,
            vec![a.clone(), b.clone()],
            CalibRole::Dark,
            &MatchConfig::default(),
            &[],
        );
        let backward = rank(
            &class,
            vec![b, a],
            CalibRole::Dark,
            &MatchConfig::default(),
            &[],
        );
        let ids: Vec<i64> = forward.iter().map(|s| s.candidate.id).collect();
        let ids2: Vec<i64> = backward.iter().map(|s| s.candidate.id).collect();
        assert_eq!(ids, ids2);
        assert_eq!(ids, vec![3, 7], "ties break on the lower id");
    }
}
