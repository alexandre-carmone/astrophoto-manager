//! Applying masters to a light: `(light − bias − k·dark) / normalized flat`.
//!
//! # The order is not negotiable
//!
//! ```text
//!   1. subtract bias        (only when the dark had its own bias removed)
//!   2. subtract k · dark
//!   3. cosmetic correction  ← here, not earlier and not later
//!   4. divide by the normalized flat
//!   5. add the pedestal, optionally clip at zero
//! ```
//!
//! Step 3's position is the one worth arguing about. A hot pixel is an *additive*
//! detector defect, so it is only identifiable once the dark's own structure is
//! gone (before that, every warm pixel looks like a defect), and it must be fixed
//! before the flat multiplies it by a position-dependent gain (after that, the
//! same defect has a different amplitude in the corner than in the centre and no
//! single threshold finds it).
//!
//! # CFA stays CFA
//!
//! Nothing here debayers. Calibration is a per-pixel operation that is correct in
//! the mosaic domain and *incorrect* after demosaicing, because interpolation
//! spreads a defect across its neighbours before the defect has been removed. The
//! consequence is that anything comparing a pixel to its neighbours — only the
//! cosmetic correction — has to step two pixels at a time to stay on one colour.
//!
//! As in [`crate::stack`], the parameter types are ungated so the frontend form
//! can build them; the pixel work is native-only.

use serde::{Deserialize, Serialize};

use crate::fits::SampleFormat;

// ── Parameters ───────────────────────────────────────────────────────────────

/// How the master dark is scaled before subtraction.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DarkScaling {
    /// `k = 1`. The only legal choice for a dark that still contains its bias,
    /// and the right default: a dark matched on exposure and temperature needs no
    /// scaling, and scaling one that was not matched hides the mismatch.
    None,
    /// `k = light exposure / dark exposure`. Requires a bias-subtracted dark,
    /// since only the thermal part of the signal scales with time.
    Exposure,
    /// `k` from a robust ratio of the light's and the dark's above-bias signal,
    /// clamped to `[1/max_ratio, max_ratio]`. For a dark whose temperature was
    /// close but not equal, where the exposure ratio is the wrong answer.
    Auto { max_ratio: f32 },
    Fixed { k: f32 },
}

/// What the master flat is divided by so that dividing by it preserves the
/// light's level.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FlatNormalization {
    Mean,
    /// More robust than the mean when the flat has dust motes or a bright edge.
    Median,
    Value { level: f32 },
    /// Normalize each CFA channel to its own mean, so a master flat from an OSC
    /// sensor does not bake the channel gain imbalance into every light.
    /// Not the default: most downstream tools expect a single-value normalized
    /// flat and do colour balance later, and doing it twice is worse than not at
    /// all.
    CfaPerChannel,
}

/// Hot and cold pixel replacement.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Cosmetic {
    /// Deviation above the local same-colour median, in MADs, to call a pixel
    /// hot. Zero disables the hot pass.
    pub hot_sigma: f32,
    /// Likewise below, for dead or cold pixels. Zero disables the cold pass.
    pub cold_sigma: f32,
    /// Sample the eight same-colour neighbours at ±2 px instead of the eight
    /// adjacent ones. **Mandatory for a CFA frame**: a 3×3 median across a Bayer
    /// mosaic compares red against green and flags most of the sensor.
    pub cfa_aware: bool,
}

impl Default for Cosmetic {
    fn default() -> Self {
        Cosmetic {
            hot_sigma: 5.0,
            cold_sigma: 5.0,
            cfa_aware: true,
        }
    }
}

/// Everything the calibrate form sends.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CalibrationParams {
    pub dark_scaling: DarkScaling,
    pub flat_normalization: FlatNormalization,
    /// Added at the end, in ADU. Keeps a background that went negative
    /// representable when the output is `U16`.
    #[serde(default)]
    pub pedestal: f32,
    /// Clamp at zero after the pedestal. Off by default: negative values are real
    /// noise, and clipping them biases the background estimate of whatever stacks
    /// these frames later.
    #[serde(default)]
    pub clip_negative: bool,
    #[serde(default)]
    pub cosmetic: Option<Cosmetic>,
    /// Floor on the flat divisor, as a fraction of the normalized flat's median.
    /// A vignetted corner or a masked pixel near zero would otherwise turn into a
    /// hundred-thousand-ADU spike.
    #[serde(default = "default_min_divisor")]
    pub flat_min_divisor: f32,
    pub output: SampleFormat,
}

fn default_min_divisor() -> f32 {
    0.05
}

impl Default for CalibrationParams {
    fn default() -> Self {
        CalibrationParams {
            dark_scaling: DarkScaling::None,
            flat_normalization: FlatNormalization::Median,
            pedestal: 0.0,
            clip_negative: false,
            cosmetic: None,
            flat_min_divisor: default_min_divisor(),
            output: SampleFormat::F32,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CalibrateError {
    #[error("{role} master is {found} samples, the light is {expected}")]
    SizeMismatch {
        role: &'static str,
        expected: usize,
        found: usize,
    },
    #[error(
        "this master dark still contains its bias, so it cannot be scaled — \
         subtract a master bias when building it, or calibrate with k = 1"
    )]
    UnscalableDark,
    #[error("dark scaling needs both exposures; the {0} exposure is unknown")]
    MissingExposure(&'static str),
    #[error("{0}")]
    Invalid(String),
}

/// What a calibration did, for the `calibrated_frames` row and the job report.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CalibrationReport {
    pub dark_scale: Option<f32>,
    pub flat_norm_value: Option<f32>,
    pub cosmetic_pixels_fixed: u64,
    /// Pixels where the flat divisor hit the floor. A large number means the
    /// flat is not usable for this light, not that the floor is wrong.
    pub flat_floor_pixels: u64,
    pub negative_before_pedestal: u64,
    pub background_median: f32,
}

// ── The engine ───────────────────────────────────────────────────────────────

#[cfg(feature = "native")]
mod engine {
    use super::*;
    use crate::model::BayerPattern;
    use crate::stats::{mad_of, median_of, percentile_of};

    /// The masters to apply, already decoded.
    ///
    /// Borrowed rather than owned because the job caches them across the whole
    /// batch: a session of 300 lights shares three masters, and re-decoding a
    /// 100 MB file per light would dominate the run.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct MasterRefs<'a> {
        pub bias: Option<&'a [f32]>,
        pub dark: Option<&'a [f32]>,
        /// Whether the dark master had its bias removed when it was stacked.
        /// Drives both whether `bias` is also subtracted and whether `k` may
        /// differ from 1 — the same physics the schema's
        /// `CHECK (is_scalable = 0 OR is_bias_subtracted = 1)` encodes.
        pub dark_is_bias_subtracted: bool,
        pub dark_exposure_s: Option<f64>,
        /// Already run through [`normalize_flat`]: this is a divisor around 1.0,
        /// not raw ADU.
        pub flat: Option<&'a [f32]>,
    }

    /// Divide a master flat by its own level so dividing a light by it preserves
    /// the light's scale, and floor the result so a near-zero pixel cannot
    /// explode.
    ///
    /// Called once per master rather than once per light. Returns the
    /// normalization value used and how many pixels hit the floor.
    ///
    /// Note the ordering constraint this creates for callers: the master's
    /// `mean_level_adu` has to be recorded *before* this runs, because the flat
    /// scorer compares it against the camera's full well and a normalized flat
    /// reads as catastrophically underexposed.
    pub fn normalize_flat(
        flat: &mut [f32],
        width: usize,
        height: usize,
        norm: FlatNormalization,
        min_divisor: f32,
        cfa: Option<BayerPattern>,
    ) -> (f32, u64) {
        if flat.is_empty() {
            return (1.0, 0);
        }

        match (norm, cfa) {
            (FlatNormalization::CfaPerChannel, Some(_)) => {
                // Four independent normalizations, one per Bayer position. The
                // pattern itself does not matter here — only that the four
                // (x mod 2, y mod 2) classes are kept apart.
                let mut level = 0f32;
                for (py, px) in [(0usize, 0usize), (0, 1), (1, 0), (1, 1)] {
                    let mut samples: Vec<f32> = Vec::new();
                    for y in (py..height).step_by(2) {
                        for x in (px..width).step_by(2) {
                            samples.push(flat[y * width + x]);
                        }
                    }
                    let m = median_of(&mut samples);
                    if m <= 0.0 {
                        continue;
                    }
                    level = level.max(m);
                    for y in (py..height).step_by(2) {
                        for x in (px..width).step_by(2) {
                            flat[y * width + x] /= m;
                        }
                    }
                }
                (level, floor_divisor(flat, min_divisor))
            }
            _ => {
                let level = match norm {
                    FlatNormalization::Value { level } => level,
                    FlatNormalization::Mean => {
                        let sum: f64 = flat.iter().map(|v| *v as f64).sum();
                        (sum / flat.len() as f64) as f32
                    }
                    // CfaPerChannel on a mono frame degrades to a plain median
                    // rather than erroring: the request is meaningless, not wrong.
                    FlatNormalization::Median | FlatNormalization::CfaPerChannel => {
                        let mut copy = flat.to_vec();
                        median_of(&mut copy)
                    }
                };
                if level > 0.0 {
                    for v in flat.iter_mut() {
                        *v /= level;
                    }
                }
                (level, floor_divisor(flat, min_divisor))
            }
        }
    }

    fn floor_divisor(flat: &mut [f32], min_divisor: f32) -> u64 {
        let floor = min_divisor.max(0.0);
        let mut hit = 0u64;
        for v in flat.iter_mut() {
            if !v.is_finite() || *v < floor {
                *v = floor.max(f32::MIN_POSITIVE);
                hit += 1;
            }
        }
        hit
    }

    /// Calibrate one light in place.
    ///
    /// `light_exposure_s` is only consulted by [`DarkScaling::Exposure`].
    pub fn calibrate(
        light: &mut [f32],
        width: usize,
        height: usize,
        masters: &MasterRefs<'_>,
        params: &CalibrationParams,
        cfa: Option<BayerPattern>,
        light_exposure_s: f64,
    ) -> Result<CalibrationReport, CalibrateError> {
        let pixels = width * height;
        if light.len() != pixels {
            return Err(CalibrateError::SizeMismatch {
                role: "light",
                expected: pixels,
                found: light.len(),
            });
        }
        for (role, master) in [
            ("bias", masters.bias),
            ("dark", masters.dark),
            ("flat", masters.flat),
        ] {
            if let Some(m) = master {
                if m.len() != pixels {
                    return Err(CalibrateError::SizeMismatch {
                        role,
                        expected: pixels,
                        found: m.len(),
                    });
                }
            }
        }

        let mut report = CalibrationReport::default();

        // ── 1. Bias ─────────────────────────────────────────────────────────
        //
        // A dark that still contains its bias already removes it, so subtracting
        // a bias as well would remove it twice — the classic wrong answer, and
        // one that produces a plausible-looking frame with a suppressed
        // background. The dark's flag is the authority; the bias is simply
        // ignored, not an error, because "I have a bias and a non-subtracted
        // dark" is a perfectly ordinary situation.
        let bias_applies = masters.bias.is_some()
            && (masters.dark.is_none() || masters.dark_is_bias_subtracted);
        if bias_applies {
            let bias = masters.bias.unwrap();
            for (v, b) in light.iter_mut().zip(bias) {
                *v -= *b;
            }
        }

        // ── 2. Dark ─────────────────────────────────────────────────────────
        if let Some(dark) = masters.dark {
            let k = dark_scale(
                light,
                dark,
                masters,
                params.dark_scaling,
                light_exposure_s,
            )?;
            report.dark_scale = Some(k);
            if k == 1.0 {
                for (v, d) in light.iter_mut().zip(dark) {
                    *v -= *d;
                }
            } else {
                for (v, d) in light.iter_mut().zip(dark) {
                    *v -= k * *d;
                }
            }
        }

        // ── 3. Cosmetic ─────────────────────────────────────────────────────
        if let Some(cosmetic) = params.cosmetic {
            report.cosmetic_pixels_fixed = correct_cosmetic(light, width, height, cosmetic, cfa);
        }

        // ── 4. Flat ─────────────────────────────────────────────────────────
        if let Some(flat) = masters.flat {
            for (v, f) in light.iter_mut().zip(flat) {
                *v /= *f;
            }
            // The caller normalized the flat, so report what it divided by; the
            // floor count belongs to the master, not to this light.
            report.flat_norm_value = Some(1.0);
        }

        // ── 5. Pedestal and clipping ────────────────────────────────────────
        report.negative_before_pedestal = light.iter().filter(|v| **v < 0.0).count() as u64;
        if params.pedestal != 0.0 {
            for v in light.iter_mut() {
                *v += params.pedestal;
            }
        }
        if params.clip_negative {
            for v in light.iter_mut() {
                if *v < 0.0 {
                    *v = 0.0;
                }
            }
        }

        let mut copy = light.to_vec();
        report.background_median = median_of(&mut copy);
        Ok(report)
    }

    /// Work out the dark's scale factor, refusing the combinations that are
    /// physically wrong rather than quietly doing them.
    fn dark_scale(
        light: &[f32],
        dark: &[f32],
        masters: &MasterRefs<'_>,
        scaling: DarkScaling,
        light_exposure_s: f64,
    ) -> Result<f32, CalibrateError> {
        // Only the thermal signal scales with exposure. A dark that still holds
        // its bias is bias + thermal, and scaling that sum scales the bias too —
        // which is why the schema will not let such a master be marked scalable.
        if !matches!(scaling, DarkScaling::None) && !masters.dark_is_bias_subtracted {
            return Err(CalibrateError::UnscalableDark);
        }

        Ok(match scaling {
            DarkScaling::None => 1.0,
            DarkScaling::Fixed { k } => {
                if !k.is_finite() || k <= 0.0 {
                    return Err(CalibrateError::Invalid(format!(
                        "dark scale must be positive and finite, got {k}"
                    )));
                }
                k
            }
            DarkScaling::Exposure => {
                let dark_exposure = masters
                    .dark_exposure_s
                    .ok_or(CalibrateError::MissingExposure("dark"))?;
                if dark_exposure <= 0.0 {
                    return Err(CalibrateError::MissingExposure("dark"));
                }
                if light_exposure_s <= 0.0 {
                    return Err(CalibrateError::MissingExposure("light"));
                }
                (light_exposure_s / dark_exposure) as f32
            }
            DarkScaling::Auto { max_ratio } => {
                if !(max_ratio > 1.0) || !max_ratio.is_finite() {
                    return Err(CalibrateError::Invalid(format!(
                        "the automatic scale limit must be greater than 1, got {max_ratio}"
                    )));
                }
                auto_scale(light, dark, max_ratio)
            }
        })
    }

    /// Ratio of the light's residual signal to the dark's, measured below the
    /// stars.
    ///
    /// The 5th–50th percentile band is deliberate: above the median the light is
    /// dominated by sky and stars, which have nothing to do with the dark
    /// current, and below the 5th it is dominated by the read noise floor. What
    /// is left is the part of both frames that is thermal.
    fn auto_scale(light: &[f32], dark: &[f32], max_ratio: f32) -> f32 {
        let sample = |v: &[f32]| {
            let mut copy: Vec<f32> = v.iter().copied().filter(|x| x.is_finite()).collect();
            if copy.is_empty() {
                return (0.0, 0.0);
            }
            let p05 = percentile_of(&mut copy, 0.05);
            let p50 = percentile_of(&mut copy, 0.50);
            (p05, p50)
        };
        let (l05, l50) = sample(light);
        let (d05, d50) = sample(dark);
        let light_span = l50 - l05;
        let dark_span = d50 - d05;
        if dark_span.abs() < f32::EPSILON {
            return 1.0;
        }
        (light_span / dark_span).clamp(1.0 / max_ratio, max_ratio)
    }

    /// Replace hot and cold pixels with the median of their same-colour
    /// neighbours.
    ///
    /// # Why the threshold is global
    ///
    /// The obvious design — compare each pixel against the MAD of its own eight
    /// neighbours — does not work. A MAD from eight samples is a very noisy
    /// estimate of σ, and wherever it comes out small by chance the threshold
    /// collapses and an ordinary pixel is declared defective. On a clean 32×32
    /// synthetic mosaic that produced twenty-five false positives.
    ///
    /// So the *residual* is local (each pixel against its own neighbourhood,
    /// which is what makes this immune to gradients and vignetting) while the
    /// *scale* is global: one robust σ measured over the whole residual map. A
    /// defect is a pixel whose residual is extreme compared to how residuals
    /// behave across this frame, which is the question actually being asked.
    fn correct_cosmetic(
        data: &mut [f32],
        width: usize,
        height: usize,
        cosmetic: Cosmetic,
        cfa: Option<BayerPattern>,
    ) -> u64 {
        let hot = cosmetic.hot_sigma > 0.0;
        let cold = cosmetic.cold_sigma > 0.0;
        if !hot && !cold || width < 3 || height < 3 {
            return 0;
        }
        // A mosaic must be sampled at ±2 to stay on one colour; a mono frame is
        // sampled at ±1, which localises a defect better.
        let step: isize = if cosmetic.cfa_aware || cfa.is_some() {
            2
        } else {
            1
        };

        let source = data.to_vec();
        let mut neighbours: Vec<f32> = Vec::with_capacity(8);

        // Pass 1: the global residual scale, from a sample of whole rows.
        //
        // Whole rows because a strided walk over the flat index would land on one
        // Bayer phase for an even width and measure the spread of a single
        // channel. An odd row stride visits both row phases.
        let mut row_stride = (height / 64).max(1);
        if row_stride % 2 == 0 {
            row_stride += 1;
        }
        let mut residuals: Vec<f32> = Vec::new();
        for y in (0..height as isize).step_by(row_stride) {
            for x in 0..width as isize {
                if let Some((median, _)) =
                    neighbour_median(&source, width, height, x, y, step, &mut neighbours)
                {
                    residuals.push(source[y as usize * width + x as usize] - median);
                }
            }
        }
        if residuals.len() < 16 {
            return 0;
        }
        let centre = median_of(&mut residuals);
        let sigma = mad_of(&residuals, centre) * 1.4826;
        if !(sigma > 0.0) {
            return 0;
        }
        let hot_bound = centre + cosmetic.hot_sigma * sigma;
        let cold_bound = centre - cosmetic.cold_sigma * sigma;

        // Pass 2: flag and replace.
        let mut fixed = 0u64;
        for y in 0..height as isize {
            for x in 0..width as isize {
                let Some((median, _)) =
                    neighbour_median(&source, width, height, x, y, step, &mut neighbours)
                else {
                    continue;
                };
                let i = y as usize * width + x as usize;
                let residual = source[i] - median;
                let is_hot = hot && residual > hot_bound;
                let is_cold = cold && residual < cold_bound;
                if is_hot || is_cold {
                    data[i] = median;
                    fixed += 1;
                }
            }
        }
        fixed
    }

    /// Median of the eight neighbours at `±step`, or `None` when too few exist.
    ///
    /// An edge pixel with almost no neighbours has no reliable local statistic,
    /// and guessing at one is how a correction eats the frame border.
    fn neighbour_median(
        source: &[f32],
        width: usize,
        height: usize,
        x: isize,
        y: isize,
        step: isize,
        scratch: &mut Vec<f32>,
    ) -> Option<(f32, usize)> {
        scratch.clear();
        for dy in [-step, 0, step] {
            for dx in [-step, 0, step] {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let (nx, ny) = (x + dx, y + dy);
                if nx < 0 || ny < 0 || nx >= width as isize || ny >= height as isize {
                    continue;
                }
                let v = source[ny as usize * width + nx as usize];
                if v.is_finite() {
                    scratch.push(v);
                }
            }
        }
        if scratch.len() < 4 {
            return None;
        }
        let count = scratch.len();
        Some((median_of(scratch), count))
    }
}

#[cfg(feature = "native")]
pub use engine::{calibrate, normalize_flat, MasterRefs};

#[cfg(all(test, feature = "native"))]
mod tests {
    use super::*;
    use crate::model::BayerPattern;

    fn lcg(seed: &mut u32) -> f32 {
        *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (*seed >> 8) as f32 / 16777216.0 - 0.5
    }

    /// A vignette falling from 1.0 at the centre to about 0.6 at the corners.
    fn vignette(width: usize, height: usize) -> Vec<f32> {
        let (cx, cy) = (width as f32 / 2.0, height as f32 / 2.0);
        let max_r2 = cx * cx + cy * cy;
        (0..width * height)
            .map(|i| {
                let (x, y) = ((i % width) as f32, (i / width) as f32);
                let r2 = (x - cx).powi(2) + (y - cy).powi(2);
                1.0 - 0.4 * (r2 / max_r2)
            })
            .collect()
    }

    #[test]
    fn a_perfect_calibration_returns_the_true_signal() {
        // Build a light from known parts, then assert calibration takes them
        // back out. Everything else in this module is a variation on this.
        let (w, h) = (16usize, 16usize);
        let signal = 1000.0f32;
        let bias = vec![500.0f32; w * h];
        let dark: Vec<f32> = (0..w * h).map(|i| 500.0 + 100.0 + (i % 7) as f32).collect();
        let mut flat: Vec<f32> = vignette(w, h).iter().map(|v| v * 20000.0).collect();

        let flat_gain = vignette(w, h);
        let light: Vec<f32> = (0..w * h)
            .map(|i| dark[i] + signal * flat_gain[i])
            .collect();

        let (level, floored) = normalize_flat(
            &mut flat,
            w,
            h,
            FlatNormalization::Mean,
            0.05,
            None,
        );
        assert!(level > 15000.0 && level < 20000.0, "level {level}");
        assert_eq!(floored, 0);

        let mut out = light.clone();
        let masters = MasterRefs {
            bias: Some(&bias),
            dark: Some(&dark),
            dark_is_bias_subtracted: false,
            dark_exposure_s: Some(300.0),
            flat: Some(&flat),
        };
        let report = calibrate(
            &mut out,
            w,
            h,
            &masters,
            &CalibrationParams::default(),
            None,
            300.0,
        )
        .unwrap();

        // The flat was normalized to its mean, so the recovered signal is the
        // true signal times (gain / mean gain) — flat, not necessarily 1000.
        let mean = out.iter().sum::<f32>() / out.len() as f32;
        for (i, v) in out.iter().enumerate() {
            assert!(
                (v - mean).abs() < 1.0,
                "pixel {i} is {v}, mean is {mean} — the field is not flat"
            );
        }
        assert!((mean - signal * flat_gain.iter().sum::<f32>() / (w * h) as f32).abs() < 5.0);
        assert_eq!(report.dark_scale, Some(1.0));
        assert_eq!(report.cosmetic_pixels_fixed, 0);
    }

    #[test]
    fn flat_division_flattens_a_synthetic_vignette() {
        let (w, h) = (32usize, 32usize);
        let gain = vignette(w, h);
        let light: Vec<f32> = gain.iter().map(|g| 1000.0 * g).collect();
        let mut flat: Vec<f32> = gain.iter().map(|g| 20000.0 * g).collect();

        let corner_before = light[0] / light[h / 2 * w + w / 2];
        assert!(
            (corner_before - 0.6).abs() < 0.05,
            "control: corner/centre is {corner_before}"
        );

        normalize_flat(&mut flat, w, h, FlatNormalization::Mean, 0.05, None);
        let mut out = light.clone();
        calibrate(
            &mut out,
            w,
            h,
            &MasterRefs {
                flat: Some(&flat),
                ..Default::default()
            },
            &CalibrationParams::default(),
            None,
            300.0,
        )
        .unwrap();

        let corner_after = out[0] / out[h / 2 * w + w / 2];
        assert!(
            (corner_after - 1.0).abs() < 0.005,
            "corner/centre is {corner_after} after flat division"
        );
    }

    #[test]
    fn dark_scaling_is_refused_for_a_dark_that_still_contains_bias() {
        let mut light = vec![1000.0f32; 4];
        let dark = vec![600.0f32; 4];
        let masters = MasterRefs {
            dark: Some(&dark),
            dark_is_bias_subtracted: false,
            dark_exposure_s: Some(150.0),
            ..Default::default()
        };
        let params = CalibrationParams {
            dark_scaling: DarkScaling::Exposure,
            ..CalibrationParams::default()
        };
        let err = calibrate(&mut light, 2, 2, &masters, &params, None, 300.0).unwrap_err();
        assert!(matches!(err, CalibrateError::UnscalableDark));
    }

    #[test]
    fn exposure_scaling_halves_a_double_length_dark() {
        let mut light = vec![1000.0f32; 4];
        let dark = vec![200.0f32; 4]; // bias-subtracted, 600 s
        let masters = MasterRefs {
            dark: Some(&dark),
            dark_is_bias_subtracted: true,
            dark_exposure_s: Some(600.0),
            ..Default::default()
        };
        let params = CalibrationParams {
            dark_scaling: DarkScaling::Exposure,
            ..CalibrationParams::default()
        };
        let report = calibrate(&mut light, 2, 2, &masters, &params, None, 300.0).unwrap();
        assert_eq!(report.dark_scale, Some(0.5));
        assert_eq!(light, vec![900.0; 4]);
    }

    #[test]
    fn a_bias_is_not_subtracted_twice_when_the_dark_still_holds_it() {
        // The failure this guards is silent: subtracting bias twice leaves a
        // plausible frame with a suppressed background.
        let bias = vec![500.0f32; 4];
        let dark = vec![600.0f32; 4]; // bias included
        let masters = MasterRefs {
            bias: Some(&bias),
            dark: Some(&dark),
            dark_is_bias_subtracted: false,
            ..Default::default()
        };
        let mut light = vec![1600.0f32; 4];
        calibrate(
            &mut light,
            2,
            2,
            &masters,
            &CalibrationParams::default(),
            None,
            300.0,
        )
        .unwrap();
        assert_eq!(light, vec![1000.0; 4], "bias was removed twice");

        // Whereas with a bias-subtracted dark, both are subtracted.
        let dark = vec![100.0f32; 4];
        let masters = MasterRefs {
            bias: Some(&bias),
            dark: Some(&dark),
            dark_is_bias_subtracted: true,
            ..Default::default()
        };
        let mut light = vec![1600.0f32; 4];
        calibrate(
            &mut light,
            2,
            2,
            &masters,
            &CalibrationParams::default(),
            None,
            300.0,
        )
        .unwrap();
        assert_eq!(light, vec![1000.0; 4]);
    }

    #[test]
    fn automatic_scaling_recovers_a_known_ratio() {
        let (w, h) = (32usize, 32usize);
        let mut seed = 0xABCD_1234u32;
        // A dark with real structure to measure against, and a light holding
        // exactly 0.5 of it.
        let dark: Vec<f32> = (0..w * h)
            .map(|i| (i % 200) as f32 + lcg(&mut seed) * 2.0)
            .collect();
        let light: Vec<f32> = dark.iter().map(|d| 0.5 * d + 1000.0).collect();

        let mut out = light.clone();
        let masters = MasterRefs {
            dark: Some(&dark),
            dark_is_bias_subtracted: true,
            ..Default::default()
        };
        let params = CalibrationParams {
            dark_scaling: DarkScaling::Auto { max_ratio: 4.0 },
            ..CalibrationParams::default()
        };
        let report = calibrate(&mut out, w, h, &masters, &params, None, 300.0).unwrap();
        let k = report.dark_scale.unwrap();
        assert!((k - 0.5).abs() < 0.05, "recovered k = {k}");
    }

    #[test]
    fn automatic_scaling_is_clamped_to_the_configured_limit() {
        let dark = vec![1.0f32, 2.0, 3.0, 4.0];
        let light = vec![100.0f32, 200.0, 300.0, 400.0]; // ratio 100
        let mut out = light.clone();
        let params = CalibrationParams {
            dark_scaling: DarkScaling::Auto { max_ratio: 4.0 },
            ..CalibrationParams::default()
        };
        let report = calibrate(
            &mut out,
            2,
            2,
            &MasterRefs {
                dark: Some(&dark),
                dark_is_bias_subtracted: true,
                ..Default::default()
            },
            &params,
            None,
            300.0,
        )
        .unwrap();
        assert_eq!(report.dark_scale, Some(4.0));
    }

    #[test]
    fn a_near_zero_flat_pixel_is_floored_not_exploded() {
        let mut flat = vec![20000.0f32; 16];
        flat[5] = 0.0;
        flat[6] = -3.0;
        flat[7] = f32::NAN;
        let (_, floored) = normalize_flat(&mut flat, 4, 4, FlatNormalization::Median, 0.05, None);
        assert_eq!(floored, 3);
        assert!(flat.iter().all(|v| v.is_finite() && *v >= 0.05));

        let mut light = vec![1000.0f32; 16];
        calibrate(
            &mut light,
            4,
            4,
            &MasterRefs {
                flat: Some(&flat),
                ..Default::default()
            },
            &CalibrationParams::default(),
            None,
            300.0,
        )
        .unwrap();
        // 1000 / 0.05 = 20000, which is large but finite and bounded — not the
        // infinity a zero divisor would give.
        assert!(light.iter().all(|v| v.is_finite()));
        assert_eq!(light[5], 20000.0);
    }

    #[test]
    fn pedestal_shifts_the_background_and_is_reported() {
        let dark = vec![600.0f32; 4];
        let mut light = vec![500.0f32; 4]; // darker than the dark: goes negative
        let params = CalibrationParams {
            pedestal: 1000.0,
            ..CalibrationParams::default()
        };
        let report = calibrate(
            &mut light,
            2,
            2,
            &MasterRefs {
                dark: Some(&dark),
                ..Default::default()
            },
            &params,
            None,
            300.0,
        )
        .unwrap();
        assert_eq!(light, vec![900.0; 4]);
        assert_eq!(report.negative_before_pedestal, 4);
        assert_eq!(report.background_median, 900.0);
    }

    #[test]
    fn negative_values_survive_unless_clipping_is_asked_for() {
        let dark = vec![600.0f32; 4];
        let mut light = vec![500.0f32; 4];
        calibrate(
            &mut light,
            2,
            2,
            &MasterRefs {
                dark: Some(&dark),
                ..Default::default()
            },
            &CalibrationParams::default(),
            None,
            300.0,
        )
        .unwrap();
        assert_eq!(light, vec![-100.0; 4], "noise was clipped by default");

        let mut light = vec![500.0f32; 4];
        let params = CalibrationParams {
            clip_negative: true,
            ..CalibrationParams::default()
        };
        calibrate(
            &mut light,
            2,
            2,
            &MasterRefs {
                dark: Some(&dark),
                ..Default::default()
            },
            &params,
            None,
            300.0,
        )
        .unwrap();
        assert_eq!(light, vec![0.0; 4]);
    }

    // ── Cosmetic correction ──────────────────────────────────────────────────

    /// A clean RGGB mosaic: red 1000, green 2000, blue 1500, plus a little noise.
    fn clean_bayer(w: usize, h: usize) -> Vec<f32> {
        let mut seed = 0x5EED_0001u32;
        (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                let base = match (y % 2, x % 2) {
                    (0, 0) => 1000.0, // R
                    (1, 1) => 1500.0, // B
                    _ => 2000.0,      // G
                };
                base + lcg(&mut seed) * 4.0
            })
            .collect()
    }

    #[test]
    fn cfa_aware_cosmetic_correction_does_not_flag_a_clean_bayer_frame() {
        // The guard on the "stay CFA" decision. Sampling ±1 across a mosaic
        // compares red against green, and every pixel then looks like a defect.
        let (w, h) = (32usize, 32usize);
        let frame = clean_bayer(w, h);

        let mut aware = frame.clone();
        let report = calibrate(
            &mut aware,
            w,
            h,
            &MasterRefs::default(),
            &CalibrationParams {
                cosmetic: Some(Cosmetic {
                    hot_sigma: 5.0,
                    cold_sigma: 5.0,
                    cfa_aware: true,
                }),
                ..CalibrationParams::default()
            },
            Some(BayerPattern::RGGB),
            300.0,
        )
        .unwrap();
        assert_eq!(
            report.cosmetic_pixels_fixed, 0,
            "a clean mosaic was reported as defective"
        );
        assert_eq!(aware, frame, "a clean mosaic was modified");
    }

    #[test]
    fn ignoring_the_mosaic_buries_a_defect_in_the_channel_spread() {
        // The concrete harm of sampling ±1 across a Bayer frame. The residual of
        // an ordinary pixel is then the gap between two *colours* — hundreds of
        // ADU — so the σ that defects are judged against is hundreds of ADU too,
        // and a genuine dead pixel disappears inside it.
        let (w, h) = (32usize, 32usize);
        let mut frame = clean_bayer(w, h);
        let dead = 20 * w + 20; // even/even: a red site, value 0
        frame[dead] = 0.0;

        let cosmetic_with = |cfa_aware: bool| CalibrationParams {
            cosmetic: Some(Cosmetic {
                hot_sigma: 5.0,
                cold_sigma: 5.0,
                cfa_aware,
            }),
            ..CalibrationParams::default()
        };

        let mut aware = frame.clone();
        calibrate(
            &mut aware,
            w,
            h,
            &MasterRefs::default(),
            &cosmetic_with(true),
            Some(BayerPattern::RGGB),
            300.0,
        )
        .unwrap();
        assert!(
            (aware[dead] - 1000.0).abs() < 10.0,
            "CFA-aware correction should have replaced the dead pixel with its \
             red neighbours' level, got {}",
            aware[dead]
        );

        let mut naive = frame.clone();
        calibrate(
            &mut naive,
            w,
            h,
            &MasterRefs::default(),
            &cosmetic_with(false),
            None,
            300.0,
        )
        .unwrap();
        assert_eq!(
            naive[dead], 0.0,
            "the control found the dead pixel after all — this test proves nothing"
        );
    }

    #[test]
    fn a_single_hot_pixel_is_replaced_by_its_same_colour_neighbours() {
        let (w, h) = (32usize, 32usize);
        let mut frame = clean_bayer(w, h);
        let hot = 10 * w + 10; // an even/even position: red
        frame[hot] = 60000.0;
        let cold = 20 * w + 20;
        frame[cold] = 0.0;

        let mut out = frame.clone();
        let report = calibrate(
            &mut out,
            w,
            h,
            &MasterRefs::default(),
            &CalibrationParams {
                cosmetic: Some(Cosmetic::default()),
                ..CalibrationParams::default()
            },
            Some(BayerPattern::RGGB),
            300.0,
        )
        .unwrap();

        assert_eq!(report.cosmetic_pixels_fixed, 2);
        // Replaced with the red neighbours' level, not the green one next door.
        assert!(
            (out[hot] - 1000.0).abs() < 10.0,
            "hot pixel became {}",
            out[hot]
        );
        assert!(
            (out[cold] - 1000.0).abs() < 10.0,
            "cold pixel became {}",
            out[cold]
        );
        // Nothing else moved.
        for i in 0..w * h {
            if i == hot || i == cold {
                continue;
            }
            assert_eq!(out[i], frame[i], "pixel {i} changed");
        }
    }

    #[test]
    fn cosmetic_correction_runs_before_the_flat_divides() {
        // A hot pixel in a vignetted corner has a different amplitude after flat
        // division than in the centre, so a threshold that finds it before
        // division would miss it after. Assert the ordering by checking the
        // corrected value is the neighbours' *pre-division* level, scaled.
        let (w, h) = (16usize, 16usize);
        let gain = vignette(w, h);
        let mut light: Vec<f32> = gain.iter().map(|g| 1000.0 * g).collect();
        let hot = 1 * w + 1;
        light[hot] = 50000.0;

        let mut flat: Vec<f32> = gain.iter().map(|g| 20000.0 * g).collect();
        normalize_flat(&mut flat, w, h, FlatNormalization::Mean, 0.05, None);

        let report = calibrate(
            &mut light,
            w,
            h,
            &MasterRefs {
                flat: Some(&flat),
                ..Default::default()
            },
            &CalibrationParams {
                cosmetic: Some(Cosmetic {
                    hot_sigma: 5.0,
                    cold_sigma: 0.0,
                    cfa_aware: false,
                }),
                ..CalibrationParams::default()
            },
            None,
            300.0,
        )
        .unwrap();
        assert_eq!(report.cosmetic_pixels_fixed, 1);
        // After correction and flattening it sits on the flat field like
        // everything else.
        let mean = light.iter().sum::<f32>() / light.len() as f32;
        assert!(
            (light[hot] - mean).abs() < 20.0,
            "corrected pixel is {} against a field mean of {mean}",
            light[hot]
        );
    }

    #[test]
    fn per_channel_flat_normalization_equalises_the_bayer_channels() {
        let (w, h) = (16usize, 16usize);
        let mut flat = clean_bayer(w, h); // R 1000, G 2000, B 1500
        let (_, floored) = normalize_flat(
            &mut flat,
            w,
            h,
            FlatNormalization::CfaPerChannel,
            0.05,
            Some(BayerPattern::RGGB),
        );
        assert_eq!(floored, 0);
        // Every channel now sits at 1.0, so dividing a light by this preserves
        // the light's own colour balance instead of imposing the flat's.
        for v in &flat {
            assert!((v - 1.0).abs() < 0.02, "channel not equalised: {v}");
        }
    }

    #[test]
    fn a_master_of_the_wrong_size_is_refused_by_role() {
        let mut light = vec![1.0f32; 4];
        let err = calibrate(
            &mut light,
            2,
            2,
            &MasterRefs {
                dark: Some(&[1.0, 2.0]),
                ..Default::default()
            },
            &CalibrationParams::default(),
            None,
            300.0,
        )
        .unwrap_err();
        match err {
            CalibrateError::SizeMismatch { role, .. } => assert_eq!(role, "dark"),
            other => panic!("wrong error: {other}"),
        }
    }

    #[test]
    fn params_round_trip_through_json() {
        let p = CalibrationParams {
            dark_scaling: DarkScaling::Auto { max_ratio: 4.0 },
            flat_normalization: FlatNormalization::Median,
            pedestal: 100.0,
            clip_negative: true,
            cosmetic: Some(Cosmetic::default()),
            flat_min_divisor: 0.05,
            output: SampleFormat::F32,
        };
        let json = serde_json::to_string(&p).unwrap();
        assert!(json.contains("\"auto\""), "{json}");
        assert_eq!(serde_json::from_str::<CalibrationParams>(&json).unwrap(), p);
    }
}
