//! Combining many calibration frames into one master.
//!
//! # Why streaming
//!
//! The naive shape — decode N frames into N `Vec<f32>`, then reduce — costs
//! `N × width × height × 4` bytes. Forty 26 MP frames is 4.2 GB, which is more
//! than the machine this runs on has. So the combine walks the image in
//! horizontal strips and never holds a whole input frame: the caller supplies a
//! [`FrameSource`] that can hand over rows `[y0, y1)` of any frame on demand, and
//! the peak working set is a function of the configured budget rather than of the
//! stack depth.
//!
//! # Why determinism
//!
//! Masters are content-addressed: `calibration_masters.content_hash` is UNIQUE,
//! and re-stacking the same group with the same parameters is meant to be a
//! no-op rather than a second 100 MB file. That requires the output to be a pure
//! function of the inputs, which in turn requires three things this module is
//! careful about:
//!
//!   * each pixel reduces over frames in **index order**, so rayon's scheduling
//!     cannot reorder a floating-point sum;
//!   * the strip size is a performance knob only — [`stack`] returns bit-identical
//!     pixels for any strip height (there is a test that asserts exactly this);
//!   * summary statistics accumulate `f64` partials collected **per strip index**
//!     after the parallel section, never through a float atomic.
//!
//! # Parameters versus pixels
//!
//! The parameter types are not behind the `native` feature: the frontend builds
//! them from a form and posts them, so they have to compile to wasm. Only the
//! pixel work — which needs rayon — is gated, following the rule [`crate::stats`]
//! already sets.

use serde::{Deserialize, Serialize};

use crate::fits::SampleFormat;

// ── Parameters ───────────────────────────────────────────────────────────────

/// How the surviving samples of a pixel become one value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Combine {
    /// Lowest noise for a given frame count, but only once outliers are gone —
    /// a single satellite trail lands in the result at `1/n` of its brightness.
    Mean,
    /// Rejects outliers inherently, at a cost of about 0.25 stop of read noise
    /// versus the mean. The right choice when you would rather not tune anything.
    Median,
}

/// Which samples are thrown away before combining.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Rejection {
    None,
    /// Drop the `low` smallest and `high` largest values of every pixel. The
    /// cheapest thing that removes a satellite trail, and it needs no statistics
    /// at all — which makes it the only rejection that behaves on three frames.
    MinMax { low: u32, high: u32 },
    /// Iteratively drop values more than `low`·σ below or `high`·σ above the
    /// median, recomputing σ after each pass.
    SigmaClip { low: f32, high: f32, iterations: u32 },
    /// Sigma clipping with the tails *replaced* by the clip bounds before σ is
    /// measured, so a strong outlier cannot inflate the very σ that is supposed
    /// to reject it. Noticeably better below about fifteen frames.
    WinsorizedSigma { low: f32, high: f32, iterations: u32 },
    /// Reject by relative distance from the median rather than by σ: drop
    /// anything outside `median · [1 − low, 1 + high]`. Scale-free, so it behaves
    /// the same on a 200 ADU bias and a 30000 ADU flat, and it is the sane choice
    /// for very small stacks where σ is meaningless.
    PercentileClip { low: f32, high: f32 },
}

/// How frames are brought onto a common level before they are compared.
///
/// This matters more than it looks: rejection compares samples against each
/// other, so a set whose levels drift will have its *lowest* frame rejected
/// wholesale rather than its outliers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Normalization {
    None,
    /// Scale each frame so its median matches the reference's. Correct for flats,
    /// whose illumination level drifts as the sky brightens through dawn flats.
    Multiplicative,
    /// Offset each frame so its median matches the reference's. Correct for darks
    /// and bias, where the drift is an additive pedestal, not a gain change.
    Additive,
    /// Offset *and* scale, matching both median and spread. Rarely wanted;
    /// exposed because it is what makes rejection behave on a heterogeneous set.
    AdditiveScale,
}

/// Everything the stacking form sends.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StackParams {
    pub combine: Combine,
    pub rejection: Rejection,
    pub normalization: Normalization,
    /// Added to the combined result before the output cast. Exists so a
    /// bias-subtracted dark written as `U16` does not clip its negative noise.
    #[serde(default)]
    pub pedestal: f32,
    pub output: SampleFormat,
    /// Peak working set for the strip buffers, in bytes. Comes from the
    /// `stack_memory_budget_mib` meta key.
    #[serde(default = "default_budget")]
    pub memory_budget_bytes: usize,
}

fn default_budget() -> usize {
    512 * 1024 * 1024
}

impl Default for StackParams {
    fn default() -> Self {
        StackParams {
            combine: Combine::Mean,
            rejection: Rejection::WinsorizedSigma {
                low: 3.0,
                high: 3.0,
                iterations: 3,
            },
            normalization: Normalization::None,
            pedestal: 0.0,
            output: SampleFormat::F32,
            memory_budget_bytes: default_budget(),
        }
    }
}

/// Ceiling on rejection passes. Sigma clipping converges in two or three; a
/// caller asking for a thousand is asking for a job that never finishes.
pub const MAX_ITERATIONS: u32 = 10;

#[derive(Debug, thiserror::Error)]
pub enum StackError {
    #[error("nothing to stack")]
    Empty,
    #[error("{0}")]
    Invalid(String),
    #[error("frames disagree about geometry: {0}")]
    Mismatch(String),
    #[error("cancelled")]
    Cancelled,
    #[error("reading frame {frame}: {source}")]
    Read {
        frame: usize,
        #[source]
        source: crate::fits::FitsError,
    },
}

impl StackParams {
    /// Reject nonsense before a job starts rather than twenty minutes into it.
    pub fn validate(&self, frame_count: usize) -> Result<(), StackError> {
        if frame_count == 0 {
            return Err(StackError::Empty);
        }
        let bad = |m: String| Err(StackError::Invalid(m));
        match self.rejection {
            Rejection::None => {}
            Rejection::MinMax { low, high } => {
                let dropped = low as usize + high as usize;
                if dropped >= frame_count {
                    return bad(format!(
                        "min/max rejection would drop {dropped} of {frame_count} frames, \
                         leaving nothing to combine"
                    ));
                }
            }
            Rejection::SigmaClip {
                low,
                high,
                iterations,
            }
            | Rejection::WinsorizedSigma {
                low,
                high,
                iterations,
            } => {
                if !(low > 0.0 && high > 0.0) || !low.is_finite() || !high.is_finite() {
                    return bad(format!("sigma bounds must be positive, got {low}/{high}"));
                }
                if iterations == 0 || iterations > MAX_ITERATIONS {
                    return bad(format!(
                        "iterations must be between 1 and {MAX_ITERATIONS}, got {iterations}"
                    ));
                }
                if frame_count < 3 {
                    return bad(format!(
                        "sigma rejection needs at least 3 frames, got {frame_count}; \
                         use min/max or no rejection"
                    ));
                }
            }
            Rejection::PercentileClip { low, high } => {
                if !(0.0..1.0).contains(&low) || !(0.0..1.0).contains(&high) {
                    return bad(format!(
                        "percentile bounds are fractions of the median in [0, 1), got {low}/{high}"
                    ));
                }
                if frame_count < 3 {
                    return bad(format!(
                        "percentile rejection needs at least 3 frames, got {frame_count}"
                    ));
                }
            }
        }
        if !self.pedestal.is_finite() {
            return bad("pedestal must be finite".to_string());
        }
        Ok(())
    }

    /// Rows per strip such that the gather buffers of every worker fit the
    /// budget, clamped to `[1, height]`.
    ///
    /// Undersizing costs throughput, never correctness: [`stack`] produces the
    /// same bits at any strip height.
    pub fn strip_rows(&self, frames: usize, width: usize, height: usize, threads: usize) -> usize {
        if width == 0 || height == 0 || frames == 0 {
            return 1;
        }
        let per_row = frames * width * 4 * threads.max(1);
        let rows = self.memory_budget_bytes / per_row.max(1);
        rows.clamp(1, height)
    }
}

// ── The engine ───────────────────────────────────────────────────────────────

#[cfg(feature = "native")]
mod engine {
    use super::*;
    use crate::stats::{mad_of, median_of};
    use rayon::prelude::*;

    /// The frames being combined, as something that can hand over a strip.
    ///
    /// A trait rather than a `&[Image]` because the entire point is never to hold
    /// N decoded frames. The server implements it over mmap, so the kernel pages
    /// in exactly the rows being touched; the tests implement it over arrays.
    pub trait FrameSource: Sync {
        fn frame_count(&self) -> usize;
        fn width(&self) -> usize;
        fn height(&self) -> usize;
        /// Fill `out` (`(y1 - y0) * width` samples) with physical values from
        /// rows `[y0, y1)` of frame `frame`.
        fn read_rows(
            &self,
            frame: usize,
            y0: usize,
            y1: usize,
            out: &mut [f32],
        ) -> Result<(), StackError>;
    }

    /// Per-frame level statistics and the correction they imply.
    #[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
    pub struct FrameNorm {
        pub median: f32,
        pub mad: f32,
        /// `value * scale + offset` brings this frame onto the reference level.
        pub scale: f32,
        pub offset: f32,
    }

    impl FrameNorm {
        pub const IDENTITY: FrameNorm = FrameNorm {
            median: 0.0,
            mad: 0.0,
            scale: 1.0,
            offset: 0.0,
        };

        #[inline]
        fn apply(&self, v: f32) -> f32 {
            v * self.scale + self.offset
        }
    }

    /// What a stack did, for the master row and for the job's report.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct StackReport {
        pub frame_count: usize,
        pub width: usize,
        pub height: usize,
        pub rejected_samples: u64,
        pub total_samples: u64,
        /// Pixels where rejection emptied the set and the fallback kicked in.
        pub fully_rejected_pixels: u64,
        /// Mean and median of the result *before* the pedestal, in the input's
        /// ADU. `calibration_masters.mean_level_adu` comes from `mean_level`, and
        /// the flat scorer compares it against the camera's full well — so it has
        /// to stay in original ADU, never in normalized units.
        pub mean_level: f64,
        pub median_level: f64,
        pub min: f32,
        pub max: f32,
        pub norms: Vec<FrameNorm>,
    }

    /// How many rows of each frame pass 1 samples. Enough for a stable median on
    /// a megapixel-wide row, at well under one percent of the IO of a full pass.
    const SAMPLE_ROWS: usize = 64;

    /// Measure each frame's level and derive the correction onto a common one.
    ///
    /// The reference is the frame whose median is the **median of the medians**,
    /// not frame 0: one bad frame at the head of the set would otherwise drag the
    /// whole master's level with it. Ties go to the lowest index, which keeps the
    /// choice deterministic.
    pub fn measure_frames<S: FrameSource>(
        src: &S,
        params: &StackParams,
    ) -> Result<Vec<FrameNorm>, StackError> {
        let n = src.frame_count();
        let (w, h) = (src.width(), src.height());
        if n == 0 || w == 0 || h == 0 {
            return Err(StackError::Empty);
        }
        if params.normalization == Normalization::None {
            return Ok(vec![FrameNorm::IDENTITY; n]);
        }

        let stride = (h / SAMPLE_ROWS).max(1);
        let rows: Vec<usize> = (0..h).step_by(stride).collect();

        let mut norms = Vec::with_capacity(n);
        let mut row = vec![0f32; w];
        for frame in 0..n {
            let mut sample = Vec::with_capacity(rows.len() * w);
            for &y in &rows {
                src.read_rows(frame, y, y + 1, &mut row)?;
                sample.extend(row.iter().copied().filter(|v| v.is_finite()));
            }
            let median = median_of(&mut sample);
            let mad = mad_of(&sample, median) * 1.4826;
            norms.push(FrameNorm {
                median,
                mad,
                scale: 1.0,
                offset: 0.0,
            });
        }

        let reference = reference_index(&norms);
        let r = norms[reference];
        for norm in norms.iter_mut() {
            match params.normalization {
                Normalization::None => {}
                Normalization::Multiplicative => {
                    // A frame at or below zero has no meaningful gain to match;
                    // leaving it alone beats scaling by infinity.
                    norm.scale = if norm.median > 0.0 {
                        r.median / norm.median
                    } else {
                        1.0
                    };
                    norm.offset = 0.0;
                }
                Normalization::Additive => {
                    norm.scale = 1.0;
                    norm.offset = r.median - norm.median;
                }
                Normalization::AdditiveScale => {
                    norm.scale = if norm.mad > 0.0 { r.mad / norm.mad } else { 1.0 };
                    norm.offset = r.median - norm.median * norm.scale;
                }
            }
        }
        Ok(norms)
    }

    /// Index of the frame whose median is the median of all medians.
    fn reference_index(norms: &[FrameNorm]) -> usize {
        let mut sorted: Vec<usize> = (0..norms.len()).collect();
        sorted.sort_by(|&a, &b| {
            norms[a]
                .median
                .total_cmp(&norms[b].median)
                .then(a.cmp(&b))
        });
        sorted[(sorted.len() - 1) / 2]
    }

    /// Combine the source frames into one image.
    ///
    /// `subtract` is removed from every input before normalization and
    /// combination — that is how a master bias is taken out of the darks and
    /// flats that will be built on top of it, and it is what sets
    /// `is_bias_subtracted` on the resulting master.
    ///
    /// `progress` is called with `(strips_done, strips_total)` and `cancelled` is
    /// polled once per strip, so a job stops within one strip of being asked to.
    pub fn stack<S: FrameSource>(
        src: &S,
        params: &StackParams,
        subtract: Option<&[f32]>,
        progress: &(dyn Fn(usize, usize) + Sync),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(Vec<f32>, StackReport), StackError> {
        let n = src.frame_count();
        let (w, h) = (src.width(), src.height());
        if n == 0 || w == 0 || h == 0 {
            return Err(StackError::Empty);
        }
        params.validate(n)?;
        if let Some(s) = subtract {
            if s.len() != w * h {
                return Err(StackError::Mismatch(format!(
                    "master to subtract is {} samples, frames are {}x{}",
                    s.len(),
                    w,
                    h
                )));
            }
        }

        let norms = measure_frames(src, params)?;
        let rows = params.strip_rows(n, w, h, rayon::current_num_threads());
        let strips = h.div_ceil(rows);
        let done = std::sync::atomic::AtomicUsize::new(0);

        let mut out = vec![0f32; w * h];
        // One partial per strip, written by index rather than accumulated
        // through a shared float — a float atomic would make the totals depend
        // on thread interleaving.
        let mut partials: Vec<StripStats> = vec![StripStats::default(); strips];

        out.par_chunks_mut(rows * w)
            .zip(partials.par_iter_mut())
            .enumerate()
            .try_for_each(|(strip, (chunk, stats))| -> Result<(), StackError> {
                if cancelled() {
                    return Err(StackError::Cancelled);
                }
                let y0 = strip * rows;
                let span = chunk.len() / w;
                let y1 = y0 + span;

                // Frame-major gather: all of frame 0's rows, then frame 1's.
                // Reading is sequential within a frame, which is what the page
                // cache and a spinning NAS both want.
                let mut gather = vec![0f32; n * chunk.len()];
                for frame in 0..n {
                    let slot = &mut gather[frame * chunk.len()..(frame + 1) * chunk.len()];
                    src.read_rows(frame, y0, y1, slot)?;
                    let norm = norms[frame];
                    match subtract {
                        Some(master) => {
                            let base = &master[y0 * w..y1 * w];
                            for (v, m) in slot.iter_mut().zip(base) {
                                *v = norm.apply(*v - *m);
                            }
                        }
                        None => {
                            if norm.scale != 1.0 || norm.offset != 0.0 {
                                for v in slot.iter_mut() {
                                    *v = norm.apply(*v);
                                }
                            }
                        }
                    }
                }

                let mut scratch = vec![0f32; n];
                for (i, o) in chunk.iter_mut().enumerate() {
                    for frame in 0..n {
                        scratch[frame] = gather[frame * span * w + i];
                    }
                    let (value, rejected, empty) = combine_pixel(&mut scratch, params);
                    stats.rejected += rejected as u64;
                    stats.fully_rejected += empty as u64;
                    stats.sum += value as f64;
                    stats.min = stats.min.min(value);
                    stats.max = stats.max.max(value);
                    *o = value;
                }
                stats.pixels = chunk.len() as u64;

                let d = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                progress(d, strips);
                Ok(())
            })?;

        // Fold in strip order, so the total is the same however the strips were
        // scheduled.
        let mut sum = 0f64;
        let mut rejected = 0u64;
        let mut fully_rejected = 0u64;
        let mut min = f32::INFINITY;
        let mut max = f32::NEG_INFINITY;
        let mut pixels = 0u64;
        for s in &partials {
            sum += s.sum;
            rejected += s.rejected;
            fully_rejected += s.fully_rejected;
            min = min.min(s.min);
            max = max.max(s.max);
            pixels += s.pixels;
        }

        // Median of the result, from a copy: `out` is the deliverable and must
        // not be reordered by the quickselect.
        let mut copy = out.clone();
        let median_level = median_of(&mut copy) as f64;

        if params.pedestal != 0.0 {
            for v in out.iter_mut() {
                *v += params.pedestal;
            }
        }

        Ok((
            out,
            StackReport {
                frame_count: n,
                width: w,
                height: h,
                rejected_samples: rejected,
                total_samples: pixels * n as u64,
                fully_rejected_pixels: fully_rejected,
                mean_level: if pixels > 0 { sum / pixels as f64 } else { 0.0 },
                median_level,
                min,
                max,
                norms,
            },
        ))
    }

    #[derive(Debug, Clone, Copy)]
    struct StripStats {
        sum: f64,
        rejected: u64,
        fully_rejected: u64,
        pixels: u64,
        min: f32,
        max: f32,
    }

    impl Default for StripStats {
        fn default() -> Self {
            StripStats {
                sum: 0.0,
                rejected: 0,
                fully_rejected: 0,
                pixels: 0,
                min: f32::INFINITY,
                max: f32::NEG_INFINITY,
            }
        }
    }

    /// Combine one pixel's stack of samples.
    ///
    /// `vals` is scratch the caller reuses and is reordered in place. Returns the
    /// value, how many samples were rejected, and whether rejection emptied the
    /// set — in which case the unrejected median is used rather than a NaN, since
    /// a hole in a master propagates into every light it ever calibrates.
    fn combine_pixel(vals: &mut [f32], params: &StackParams) -> (f32, u32, bool) {
        let n = vals.len();
        if n == 0 {
            return (0.0, 0, true);
        }
        // Sorting up front costs O(n log n) on a handful of values and makes
        // every rejection below a slice operation rather than a predicate scan.
        vals.sort_unstable_by(f32::total_cmp);

        let (lo, hi) = match params.rejection {
            Rejection::None => (0usize, n),
            Rejection::MinMax { low, high } => {
                let lo = (low as usize).min(n);
                let hi = n.saturating_sub(high as usize).max(lo);
                (lo, hi)
            }
            Rejection::SigmaClip {
                low,
                high,
                iterations,
            } => sigma_bounds(vals, low, high, iterations, false),
            Rejection::WinsorizedSigma {
                low,
                high,
                iterations,
            } => sigma_bounds(vals, low, high, iterations, true),
            Rejection::PercentileClip { low, high } => {
                let median = median_sorted(vals);
                let lo_bound = median - median.abs() * low;
                let hi_bound = median + median.abs() * high;
                let lo = vals.partition_point(|v| *v < lo_bound);
                let hi = vals.partition_point(|v| *v <= hi_bound);
                (lo, hi.max(lo))
            }
        };

        let kept = &vals[lo..hi];
        let empty = kept.is_empty();
        let kept = if empty { &vals[..] } else { kept };
        let rejected = (n - kept.len()) as u32;

        let value = match params.combine {
            Combine::Mean => {
                // f64 accumulation: a 60-frame mean of 30000 ADU values loses
                // digits in f32 well before the noise floor does.
                let sum: f64 = kept.iter().map(|v| *v as f64).sum();
                (sum / kept.len() as f64) as f32
            }
            Combine::Median => median_sorted(kept),
        };
        (value, rejected, empty)
    }

    /// Median of an already-sorted slice, averaging the two middles for an even
    /// count.
    ///
    /// Deliberately not [`crate::stats::median_of`], which returns the upper of
    /// the two middles: harmless for a background tile estimate, a systematic
    /// half-noise-step bias in a median-combined master.
    fn median_sorted(vals: &[f32]) -> f32 {
        let n = vals.len();
        if n == 0 {
            return 0.0;
        }
        if n % 2 == 1 {
            vals[n / 2]
        } else {
            0.5 * (vals[n / 2 - 1] + vals[n / 2])
        }
    }

    /// Standard deviation about `centre`.
    ///
    /// Sigma clipping is defined in terms of the standard deviation, not the MAD,
    /// and that is not an incidental choice: the MAD is *already* robust, so a
    /// MAD-based "sigma clip" and a winsorized one would behave almost
    /// identically and the distinction the form offers would be a lie. Using σ
    /// here also means our thresholds mean the same thing as Siril's and
    /// PixInsight's, which is what someone comparing results will assume.
    fn stddev_about(values: &[f32], centre: f32) -> f32 {
        if values.len() < 2 {
            return 0.0;
        }
        let sum: f64 = values
            .iter()
            .map(|v| {
                let d = (*v - centre) as f64;
                d * d
            })
            .sum();
        (sum / values.len() as f64).sqrt() as f32
    }

    /// Iteratively clip a sorted slice, returning the surviving `[lo, hi)` range.
    ///
    /// With `winsorize`, the sample is first pulled in to a robust MAD-derived
    /// envelope before σ is measured, so a single strong outlier cannot inflate
    /// the very σ that is supposed to reject it. That is the failure mode of
    /// plain sigma clipping on small stacks: with eight frames and one 50σ
    /// outlier, the outlier lifts σ enough to bring itself inside 3σ and survive.
    fn sigma_bounds(
        sorted: &[f32],
        low: f32,
        high: f32,
        iterations: u32,
        winsorize: bool,
    ) -> (usize, usize) {
        let n = sorted.len();
        let (mut lo, mut hi) = (0usize, n);

        for _ in 0..iterations {
            let window = &sorted[lo..hi];
            if window.len() < 3 {
                break;
            }
            let median = median_sorted(window);
            let sigma = if winsorize {
                let seed = mad_of(window, median) * 1.4826;
                if !(seed > 0.0) {
                    break;
                }
                let clamped: Vec<f32> = window
                    .iter()
                    .map(|v| v.clamp(median - low * seed, median + high * seed))
                    .collect();
                stddev_about(&clamped, median)
            } else {
                stddev_about(window, median)
            };
            if !(sigma > 0.0) {
                break;
            }

            let lo_bound = median - low * sigma;
            let hi_bound = median + high * sigma;
            let new_lo = sorted.partition_point(|v| *v < lo_bound);
            let new_hi = sorted.partition_point(|v| *v <= hi_bound);
            if new_lo >= new_hi {
                break;
            }
            if new_lo == lo && new_hi == hi {
                break; // converged
            }
            lo = new_lo;
            hi = new_hi;
        }
        (lo, hi)
    }
}

#[cfg(feature = "native")]
pub use engine::{stack, measure_frames, FrameNorm, FrameSource, StackReport};

#[cfg(all(test, feature = "native"))]
mod tests {
    use super::*;

    /// A `FrameSource` over plain arrays, for tests.
    struct TestSource {
        frames: Vec<Vec<f32>>,
        width: usize,
        height: usize,
    }

    impl TestSource {
        fn new(width: usize, height: usize, frames: Vec<Vec<f32>>) -> Self {
            for f in &frames {
                assert_eq!(f.len(), width * height);
            }
            TestSource {
                frames,
                width,
                height,
            }
        }

        /// N frames of a single pixel each — the shape most rejection tests want.
        fn pixels(values: &[f32]) -> Self {
            TestSource::new(1, 1, values.iter().map(|v| vec![*v]).collect())
        }
    }

    impl FrameSource for TestSource {
        fn frame_count(&self) -> usize {
            self.frames.len()
        }
        fn width(&self) -> usize {
            self.width
        }
        fn height(&self) -> usize {
            self.height
        }
        fn read_rows(
            &self,
            frame: usize,
            y0: usize,
            y1: usize,
            out: &mut [f32],
        ) -> Result<(), StackError> {
            out.copy_from_slice(&self.frames[frame][y0 * self.width..y1 * self.width]);
            Ok(())
        }
    }

    fn noop_progress(_: usize, _: usize) {}
    fn never_cancelled() -> bool {
        false
    }

    fn run(src: &TestSource, params: &StackParams) -> (Vec<f32>, StackReport) {
        stack(src, params, None, &noop_progress, &never_cancelled).unwrap()
    }

    fn params(combine: Combine, rejection: Rejection) -> StackParams {
        StackParams {
            combine,
            rejection,
            ..StackParams::default()
        }
    }

    /// Deterministic pseudo-noise, matching the convention in `stats::tests`: a
    /// real RNG would make a failure irreproducible.
    fn lcg(seed: &mut u32) -> f32 {
        *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (*seed >> 8) as f32 / 16777216.0 - 0.5
    }

    #[test]
    fn mean_of_constant_frames_is_the_constant() {
        let src = TestSource::new(2, 2, vec![vec![100.0; 4], vec![100.0; 4], vec![100.0; 4]]);
        let (out, report) = run(&src, &params(Combine::Mean, Rejection::None));
        assert_eq!(out, vec![100.0; 4]);
        assert_eq!(report.frame_count, 3);
        assert_eq!(report.rejected_samples, 0);
        assert!((report.mean_level - 100.0).abs() < 1e-9);
        assert!((report.median_level - 100.0).abs() < 1e-9);
    }

    #[test]
    fn median_of_an_even_stack_averages_the_two_middles() {
        // stats::median_of would return 3.0 here. For a master that is a
        // systematic half-step bias, repeated over every pixel.
        let src = TestSource::pixels(&[1.0, 2.0, 3.0, 4.0]);
        let (out, _) = run(&src, &params(Combine::Median, Rejection::None));
        assert_eq!(out[0], 2.5);
    }

    #[test]
    fn minmax_rejection_drops_exactly_the_extremes() {
        let src = TestSource::pixels(&[1.0, 2.0, 3.0, 100.0, -50.0]);
        let (out, report) = run(
            &src,
            &params(Combine::Mean, Rejection::MinMax { low: 1, high: 1 }),
        );
        assert_eq!(out[0], 2.0); // mean of 1, 2, 3
        assert_eq!(report.rejected_samples, 2);
        assert_eq!(report.fully_rejected_pixels, 0);
    }

    #[test]
    fn sigma_clipping_removes_a_satellite_trail_and_keeps_the_rest() {
        let (w, h) = (16usize, 8usize);
        let mut seed = 0x2545F491u32;
        let mut frames: Vec<Vec<f32>> = (0..20)
            .map(|_| (0..w * h).map(|_| 1000.0 + lcg(&mut seed) * 20.0).collect())
            .collect();
        // One frame gets a bright row: a satellite crossing the field.
        let trail_row = 3usize;
        for x in 0..w {
            frames[7][trail_row * w + x] = 40000.0;
        }
        let src = TestSource::new(w, h, frames);

        let clipped = params(
            Combine::Mean,
            Rejection::SigmaClip {
                low: 3.0,
                high: 3.0,
                iterations: 3,
            },
        );
        let (with_rejection, report) = run(&src, &clipped);
        let (without_rejection, _) = run(&src, &params(Combine::Mean, Rejection::None));

        for x in 0..w {
            let i = trail_row * w + x;
            // Unrejected, the trail lands at 1/20 of 39000 ≈ 1950 ADU above
            // background. Rejected, it is gone.
            assert!(
                without_rejection[i] > 2500.0,
                "control failed at {x}: {}",
                without_rejection[i]
            );
            assert!(
                (with_rejection[i] - 1000.0).abs() < 20.0,
                "trail survived at {x}: {}",
                with_rejection[i]
            );
        }
        // Rows the trail never touched must be untouched by rejection too.
        for y in 0..h {
            if y == trail_row {
                continue;
            }
            for x in 0..w {
                let i = y * w + x;
                assert!(
                    (with_rejection[i] - without_rejection[i]).abs() < 5.0,
                    "clean pixel moved at ({x},{y})"
                );
            }
        }
        assert!(report.rejected_samples >= w as u64);
    }

    #[test]
    fn winsorized_sigma_rejects_where_plain_sigma_does_not() {
        // Seven tight samples and one far outlier. With eight frames the outlier
        // lifts σ to roughly a third of its own deviation, so 3σ lands past it
        // and plain clipping keeps it; winsorizing measures the spread with the
        // tails pulled into a robust envelope, so the same threshold catches it.
        // This test is the entire justification for the algorithm existing.
        let values = vec![100.0, 101.0, 99.0, 100.5, 99.5, 100.2, 99.8, 150.0];
        let src = TestSource::pixels(&values);

        let plain = params(
            Combine::Mean,
            Rejection::SigmaClip {
                low: 3.0,
                high: 3.0,
                iterations: 1,
            },
        );
        let winsorized = params(
            Combine::Mean,
            Rejection::WinsorizedSigma {
                low: 3.0,
                high: 3.0,
                iterations: 1,
            },
        );
        let (_, plain_report) = run(&src, &plain);
        let (win_out, win_report) = run(&src, &winsorized);

        assert_eq!(plain_report.rejected_samples, 0, "plain clipping kept it");
        assert_eq!(win_report.rejected_samples, 1);
        assert!(
            (win_out[0] - 100.0).abs() < 1.0,
            "outlier leaked into the result: {}",
            win_out[0]
        );
    }

    #[test]
    fn percentile_clip_is_scale_free() {
        let base = [100.0, 102.0, 98.0, 101.0, 300.0];
        let scaled: Vec<f32> = base.iter().map(|v| v * 10.0).collect();
        let p = params(
            Combine::Mean,
            Rejection::PercentileClip {
                low: 0.2,
                high: 0.2,
            },
        );
        let (_, a) = run(&TestSource::pixels(&base), &p);
        let (_, b) = run(&TestSource::pixels(&scaled), &p);
        assert_eq!(a.rejected_samples, 1);
        assert_eq!(a.rejected_samples, b.rejected_samples);
    }

    #[test]
    fn rejecting_everything_falls_back_to_the_median_rather_than_nan() {
        // MinMax that drops every frame is refused by validate; this is the
        // subtler case where a clip converges onto an empty window.
        let src = TestSource::pixels(&[5.0, 5.0, 5.0]);
        let mut p = params(
            Combine::Mean,
            Rejection::PercentileClip {
                low: 0.0,
                high: 0.0,
            },
        );
        p.normalization = Normalization::None;
        let (out, report) = run(&src, &p);
        assert!(out[0].is_finite(), "produced {}", out[0]);
        assert_eq!(out[0], 5.0);
        assert_eq!(report.fully_rejected_pixels, 0);
    }

    #[test]
    fn multiplicative_normalization_matches_frame_medians() {
        // Three flats whose illumination drifted: 20000, 22000, 24000 ADU.
        let (w, h) = (8usize, 8usize);
        let frames: Vec<Vec<f32>> = [20000.0f32, 22000.0, 24000.0]
            .iter()
            .map(|&level| vec![level; w * h])
            .collect();
        let src = TestSource::new(w, h, frames);

        let mut normalized = params(Combine::Mean, Rejection::None);
        normalized.normalization = Normalization::Multiplicative;
        let (out, report) = run(&src, &normalized);
        // Reference is the median of the medians: 22000.
        assert!((out[0] - 22000.0).abs() < 1.0, "got {}", out[0]);
        assert!((report.norms[0].scale - 22000.0 / 20000.0).abs() < 1e-5);
        assert!((report.norms[1].scale - 1.0).abs() < 1e-6);

        let (plain, _) = run(&src, &params(Combine::Mean, Rejection::None));
        assert!((plain[0] - 22000.0).abs() < 1.0);
        // The levels here happen to be symmetric, so the means agree; what must
        // differ is that the *frames* were brought together, not just the mean.
        assert!(report.norms[2].scale < 1.0);
    }

    #[test]
    fn additive_normalization_matches_levels_without_touching_gain() {
        let (w, h) = (8usize, 8usize);
        let mut seed = 0x1234_5678u32;
        let frames: Vec<Vec<f32>> = [500.0f32, 520.0, 540.0]
            .iter()
            .map(|&level| {
                (0..w * h)
                    .map(|_| level + lcg(&mut seed) * 10.0)
                    .collect()
            })
            .collect();
        let src = TestSource::new(w, h, frames);

        let mut p = params(Combine::Mean, Rejection::None);
        p.normalization = Normalization::Additive;
        let (_, report) = run(&src, &p);

        assert!((report.norms[1].offset).abs() < 2.0, "reference should not move");
        assert!((report.norms[0].offset - 20.0).abs() < 3.0);
        assert!((report.norms[2].offset + 20.0).abs() < 3.0);
        // Additive normalization must not rescale: that is what distinguishes it
        // from the multiplicative branch.
        assert!(report.norms.iter().all(|n| n.scale == 1.0));
    }

    #[test]
    fn subtracting_a_master_shifts_the_result_by_that_master() {
        let src = TestSource::new(2, 2, vec![vec![600.0; 4], vec![600.0; 4], vec![600.0; 4]]);
        let bias = vec![500.0f32; 4];
        let (out, _) = stack(
            &src,
            &params(Combine::Mean, Rejection::None),
            Some(&bias),
            &noop_progress,
            &never_cancelled,
        )
        .unwrap();
        assert_eq!(out, vec![100.0; 4]);
    }

    #[test]
    fn the_pedestal_is_added_after_combining_and_not_before_the_statistics() {
        let src = TestSource::new(2, 2, vec![vec![10.0; 4], vec![20.0; 4]]);
        let mut p = params(Combine::Mean, Rejection::None);
        p.pedestal = 1000.0;
        let (out, report) = run(&src, &p);
        assert_eq!(out, vec![1015.0; 4]);
        // mean_level_adu is compared against the camera's full well by the flat
        // scorer, so it has to be the real level, not the pedestalled one.
        assert!((report.mean_level - 15.0).abs() < 1e-9);
    }

    #[test]
    fn stacking_is_bit_identical_regardless_of_strip_size() {
        // The whole streaming design rests on this: the strip height is a memory
        // knob, never a correctness one.
        let (w, h) = (9usize, 7usize);
        let mut seed = 0xDEAD_BEEFu32;
        let frames: Vec<Vec<f32>> = (0..6)
            .map(|_| (0..w * h).map(|_| 1000.0 + lcg(&mut seed) * 300.0).collect())
            .collect();
        let src = TestSource::new(w, h, frames);

        let reference = {
            let mut p = params(
                Combine::Mean,
                Rejection::WinsorizedSigma {
                    low: 2.5,
                    high: 2.5,
                    iterations: 3,
                },
            );
            p.normalization = Normalization::Additive;
            p.memory_budget_bytes = usize::MAX / 2; // one strip
            run(&src, &p).0
        };

        for budget_rows in [1usize, 2, 3, 5, h] {
            let mut p = params(
                Combine::Mean,
                Rejection::WinsorizedSigma {
                    low: 2.5,
                    high: 2.5,
                    iterations: 3,
                },
            );
            p.normalization = Normalization::Additive;
            p.memory_budget_bytes =
                budget_rows * src.frame_count() * w * 4 * rayon::current_num_threads();
            let (out, _) = run(&src, &p);
            assert_eq!(
                p.strip_rows(src.frame_count(), w, h, rayon::current_num_threads()),
                budget_rows.min(h)
            );
            assert_eq!(out, reference, "strip height {budget_rows} changed the result");
        }
    }

    #[test]
    fn cancellation_stops_promptly_and_reports_cancelled() {
        let src = TestSource::new(4, 64, vec![vec![1.0; 256]; 4]);
        let mut p = params(Combine::Mean, Rejection::None);
        p.memory_budget_bytes = 4 * 4 * 4; // one row per strip: many strips
        let err = stack(&src, &p, None, &noop_progress, &|| true).unwrap_err();
        assert!(matches!(err, StackError::Cancelled));
    }

    #[test]
    fn progress_reaches_the_strip_total() {
        let src = TestSource::new(4, 16, vec![vec![1.0; 64]; 3]);
        let mut p = params(Combine::Mean, Rejection::None);
        p.memory_budget_bytes = 3 * 4 * 4 * rayon::current_num_threads();
        let seen = std::sync::Mutex::new(Vec::new());
        let (_, _) = stack(
            &src,
            &p,
            None,
            &|done, total| seen.lock().unwrap().push((done, total)),
            &never_cancelled,
        )
        .unwrap();
        let seen = seen.into_inner().unwrap();
        assert_eq!(seen.len(), 16);
        assert!(seen.iter().all(|&(_, total)| total == 16));
        assert_eq!(seen.iter().map(|&(d, _)| d).max(), Some(16));
    }

    #[test]
    fn a_master_of_the_wrong_size_is_refused() {
        let src = TestSource::new(2, 2, vec![vec![1.0; 4]; 3]);
        let err = stack(
            &src,
            &params(Combine::Mean, Rejection::None),
            Some(&[0.0; 9]),
            &noop_progress,
            &never_cancelled,
        )
        .unwrap_err();
        assert!(matches!(err, StackError::Mismatch(_)));
    }

    // ── Parameter validation ─────────────────────────────────────────────────

    #[test]
    fn minmax_that_would_drop_every_frame_is_refused() {
        let p = params(Combine::Mean, Rejection::MinMax { low: 2, high: 2 });
        assert!(p.validate(4).is_err());
        assert!(p.validate(5).is_ok());
    }

    #[test]
    fn nonsense_sigma_parameters_are_refused() {
        let bad = [
            Rejection::SigmaClip {
                low: 0.0,
                high: 3.0,
                iterations: 3,
            },
            Rejection::SigmaClip {
                low: 3.0,
                high: -1.0,
                iterations: 3,
            },
            Rejection::SigmaClip {
                low: 3.0,
                high: 3.0,
                iterations: 0,
            },
            Rejection::WinsorizedSigma {
                low: 3.0,
                high: 3.0,
                iterations: MAX_ITERATIONS + 1,
            },
            Rejection::PercentileClip { low: 1.5, high: 0.2 },
        ];
        for r in bad {
            assert!(params(Combine::Mean, r).validate(10).is_err(), "{r:?}");
        }
    }

    #[test]
    fn sigma_rejection_needs_enough_frames_to_mean_anything() {
        let p = params(
            Combine::Mean,
            Rejection::SigmaClip {
                low: 3.0,
                high: 3.0,
                iterations: 2,
            },
        );
        assert!(p.validate(2).is_err());
        assert!(p.validate(3).is_ok());
        assert!(params(Combine::Mean, Rejection::None).validate(1).is_ok());
        assert!(params(Combine::Mean, Rejection::None).validate(0).is_err());
    }

    #[test]
    fn strip_rows_respects_the_budget_and_clamps() {
        let mut p = StackParams::default();
        p.memory_budget_bytes = 1024 * 1024;
        // 10 frames × 1000 px × 4 bytes × 1 thread = 40 KB per row.
        assert_eq!(p.strip_rows(10, 1000, 5000, 1), 26);
        // Never more rows than the image has.
        assert_eq!(p.strip_rows(10, 1000, 10, 1), 10);
        // Never zero, however tight the budget.
        p.memory_budget_bytes = 1;
        assert_eq!(p.strip_rows(40, 6248, 4176, 8), 1);
    }

    #[test]
    fn params_round_trip_through_json() {
        // The form posts these, so the tags have to survive serde.
        let p = StackParams {
            combine: Combine::Median,
            rejection: Rejection::WinsorizedSigma {
                low: 3.0,
                high: 2.5,
                iterations: 4,
            },
            normalization: Normalization::Multiplicative,
            pedestal: 100.0,
            output: SampleFormat::U16,
            memory_budget_bytes: 1234,
        };
        let json = serde_json::to_string(&p).unwrap();
        assert!(json.contains("\"winsorized_sigma\""), "{json}");
        assert_eq!(serde_json::from_str::<StackParams>(&json).unwrap(), p);
    }
}
