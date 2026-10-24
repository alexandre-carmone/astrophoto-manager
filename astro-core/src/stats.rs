//! Star detection, frame quality metrics and thumbnail generation.
//!
//! Everything here is hand-written rather than delegated to OpenCV or SEP: the
//! algorithms are a few hundred lines, and avoiding a C dependency keeps the
//! build a plain `cargo build` on every platform.
//!
//! The pipeline is:
//!
//! 1. Reduce the frame to a single working plane (2×2 block-averaging a CFA
//!    frame, which is a valid quasi-luminance and skips debayering entirely).
//! 2. Model the background on a coarse tile grid using median/MAD, which is
//!    robust to the stars themselves.
//! 3. Threshold at 5σ above the local background and label connected components.
//! 4. Measure each blob's moments for FWHM and eccentricity, and its flux-weighted
//!    mean radius for HFR.
//! 5. Aggregate with medians, because a mean is hostage to the one satellite
//!    trail that got through.
//!
//! Bumping [`DETECTOR_VERSION`] marks every stored measurement stale so a
//! background pass can recompute it.

use crate::fits::{BitPix, Image};
use crate::model::{BayerPattern, RowOrder};

/// Increment when any measurement in this module changes meaning.
pub const DETECTOR_VERSION: i64 = 1;

/// Detection threshold in units of the local background sigma. 5σ is the
/// conventional choice: low enough to find plenty of stars for a stable median,
/// high enough that noise peaks do not flood the labeller.
const DETECT_SIGMA: f32 = 5.0;
/// Background tiles. 64 px is small enough to follow gradients from light
/// pollution and amp glow, large enough that each tile's median is well
/// determined (4096 samples).
const TILE: usize = 64;
/// Blobs smaller than this are noise or single hot pixels.
const MIN_BLOB_AREA: usize = 5;
/// Blobs larger than this are galaxies, nebulosity or satellite trails, not
/// point sources whose FWHM means anything.
const MAX_BLOB_AREA: usize = 1000;
/// Sharpness cut. A single hot pixel is a delta function; after the 3×3
/// binomial smooth it becomes a blob of sigma 0.707 px (FWHM 1.66), which is
/// large enough in *area* to clear [`MIN_BLOB_AREA`] and would otherwise be
/// counted as a star. No real star can be narrower than the smoothing kernel's
/// own response, so anything below this is instrumental.
const MIN_FWHM_PX: f64 = 2.0;
/// Cap on how many blobs get the expensive second-pass HFR measurement. Keeps
/// the cost bounded on a rich star field without changing the median materially.
const MAX_MEASURED_STARS: usize = 3000;
/// Below this many detections the median is dominated by chance, so the shape
/// metrics are reported as unknown rather than as a misleading number.
const MIN_STARS_FOR_STATS: usize = 8;

/// A single detected star.
#[derive(Debug, Clone, Copy)]
pub struct Star {
    pub x: f32,
    pub y: f32,
    /// Background-subtracted sum over the blob.
    pub flux: f32,
    pub peak: f32,
    pub hfr: f32,
    pub fwhm: f32,
    pub eccentricity: f32,
}

/// Aggregate quality measurements for one frame.
///
/// All lengths are in pixels *of the original frame* — the detector may have
/// worked on a 2×-decimated image, and the scaling is undone before reporting.
#[derive(Debug, Clone, Default)]
pub struct FrameStats {
    pub star_count: usize,
    /// Median half-flux radius. The single best focus indicator.
    pub hfr_px: Option<f32>,
    /// Median absolute deviation of HFR — high values mean the frame was
    /// trailed or hit by a gust, even when the median looks acceptable.
    pub hfr_mad_px: Option<f32>,
    pub fwhm_px: Option<f32>,
    pub fwhm_arcsec: Option<f32>,
    pub eccentricity: Option<f32>,
    /// 90th percentile eccentricity, which catches partial trailing that the
    /// median absorbs.
    pub eccentricity_p90: Option<f32>,
    pub background_median: f32,
    pub background_sigma: f32,
    pub snr_estimate: Option<f32>,
    pub saturated_fraction: f32,
    pub min_adu: f32,
    pub max_adu: f32,
    pub mean_adu: f32,
    /// Factor the detector decimated by (2 for CFA frames, 1 otherwise).
    pub detection_bin: u32,
}

/// Inputs the measurement needs beyond the pixels themselves.
#[derive(Debug, Clone, Copy, Default)]
pub struct StatsOptions {
    /// Present for one-shot-colour frames; triggers the 2×2 CFA reduction.
    pub bayer: Option<BayerPattern>,
    /// Arcseconds per pixel in the *original* frame, used to report FWHM in
    /// arcseconds. Without it the arcsecond field stays None.
    pub pixel_scale_asec: Option<f64>,
    /// Value at which the sensor clips. Falls back to the FITS type's ceiling.
    /// Ignored for normalised float data, where an ADU ceiling means nothing;
    /// see [`NORMALISED_SATURATION`].
    pub saturation_adu: Option<f32>,
}

/// Clipping level assumed for normalised floating-point data.
///
/// Siril and PixInsight write calibrated lights as 32-bit floats scaled to
/// `[0, 1]`, so the camera's full well (65535 ADU) would never trigger and every
/// saturated star would be measured as if it were a real profile. Dark
/// subtraction and the flat division move a clipped pixel a little either side
/// of 1.0, hence the margin.
pub const NORMALISED_SATURATION: f32 = 0.95;

/// Whether a frame holds floating-point samples scaled to roughly `[0, 1]`.
pub fn is_normalised(image: &Image, max: f32) -> bool {
    matches!(image.spec.bitpix, BitPix::F32 | BitPix::F64) && max <= 1.5
}

/// A grid of per-tile background level and noise.
///
/// Kept as a coarse grid and interpolated on demand rather than expanded to a
/// full-resolution array: for a 26 MP frame that would be another 100 MB of
/// allocation for no accuracy gain.
#[derive(Debug, Clone)]
pub struct Background {
    tiles_x: usize,
    tiles_y: usize,
    median: Vec<f32>,
    sigma: Vec<f32>,
    pub global_median: f32,
    pub global_sigma: f32,
}

impl Background {
    /// Bilinearly interpolated background level at a pixel.
    #[inline]
    pub fn level_at(&self, x: usize, y: usize) -> f32 {
        self.sample(&self.median, x, y)
    }

    #[inline]
    pub fn sigma_at(&self, x: usize, y: usize) -> f32 {
        self.sample(&self.sigma, x, y)
    }

    #[inline]
    fn sample(&self, grid: &[f32], x: usize, y: usize) -> f32 {
        if self.tiles_x == 1 && self.tiles_y == 1 {
            return grid[0];
        }
        // Tile centres sit at (i + 0.5) * TILE, so shift by half a tile before
        // dividing to get the fractional position between centres.
        let fx = (x as f32 / TILE as f32) - 0.5;
        let fy = (y as f32 / TILE as f32) - 0.5;
        let x0 = fx.floor().max(0.0) as usize;
        let y0 = fy.floor().max(0.0) as usize;
        let x1 = (x0 + 1).min(self.tiles_x - 1);
        let y1 = (y0 + 1).min(self.tiles_y - 1);
        let x0 = x0.min(self.tiles_x - 1);
        let y0 = y0.min(self.tiles_y - 1);
        let tx = (fx - x0 as f32).clamp(0.0, 1.0);
        let ty = (fy - y0 as f32).clamp(0.0, 1.0);

        let v00 = grid[y0 * self.tiles_x + x0];
        let v10 = grid[y0 * self.tiles_x + x1];
        let v01 = grid[y1 * self.tiles_x + x0];
        let v11 = grid[y1 * self.tiles_x + x1];
        let top = v00 + (v10 - v00) * tx;
        let bot = v01 + (v11 - v01) * tx;
        top + (bot - top) * ty
    }
}

/// A single-channel working image, possibly decimated from the original.
#[derive(Debug, Clone)]
pub struct Plane {
    pub width: usize,
    pub height: usize,
    pub data: Vec<f32>,
    /// How much the plane was decimated relative to the source frame.
    pub bin: u32,
}

impl Plane {
    #[inline]
    pub fn at(&self, x: usize, y: usize) -> f32 {
        self.data[y * self.width + x]
    }
}

/// Reduce a frame to the single plane the detector works on.
///
/// For a CFA frame this averages each 2×2 Bayer cell. That is a legitimate
/// luminance proxy (every cell contains one red, one blue and two greens
/// regardless of the pattern's orientation), it costs a single pass, it halves
/// the pixel count, and it sidesteps debayering entirely — which matters because
/// a naive debayer would introduce its own PSF and corrupt the very FWHM we are
/// trying to measure.
pub fn to_plane(image: &Image, opts: &StatsOptions) -> Plane {
    let w = image.width();
    let h = image.height();

    if opts.bayer.is_none() {
        return Plane {
            width: w,
            height: h,
            data: image.data.clone(),
            bin: 1,
        };
    }

    let dw = w / 2;
    let dh = h / 2;
    let mut data = Vec::with_capacity(dw * dh);
    for y in 0..dh {
        let r0 = 2 * y * w;
        let r1 = (2 * y + 1) * w;
        for x in 0..dw {
            let i = 2 * x;
            let sum = image.data[r0 + i]
                + image.data[r0 + i + 1]
                + image.data[r1 + i]
                + image.data[r1 + i + 1];
            data.push(sum * 0.25);
        }
    }
    Plane {
        width: dw,
        height: dh,
        data,
        bin: 2,
    }
}

/// Model the background on a tile grid using clipped median and MAD.
///
/// Median and MAD rather than mean and standard deviation because the stars are
/// *in* the data being measured: a mean is pulled up by every bright star, while
/// a median is not moved at all until stars occupy half the tile.
pub fn estimate_background(plane: &Plane) -> Background {
    let tiles_x = plane.width.div_ceil(TILE).max(1);
    let tiles_y = plane.height.div_ceil(TILE).max(1);
    let mut median = vec![0.0f32; tiles_x * tiles_y];
    let mut sigma = vec![0.0f32; tiles_x * tiles_y];

    let mut buf: Vec<f32> = Vec::with_capacity(TILE * TILE);
    for ty in 0..tiles_y {
        for tx in 0..tiles_x {
            buf.clear();
            let x0 = tx * TILE;
            let y0 = ty * TILE;
            let x1 = (x0 + TILE).min(plane.width);
            let y1 = (y0 + TILE).min(plane.height);
            for y in y0..y1 {
                buf.extend_from_slice(&plane.data[y * plane.width + x0..y * plane.width + x1]);
            }
            let (m, s) = clipped_median_mad(&mut buf);
            median[ty * tiles_x + tx] = m;
            sigma[ty * tiles_x + tx] = s;
        }
    }

    let mut med_copy = median.clone();
    let mut sig_copy = sigma.clone();
    let global_median = median_of(&mut med_copy);
    let global_sigma = median_of(&mut sig_copy);

    Background {
        tiles_x,
        tiles_y,
        median,
        sigma,
        global_median,
        global_sigma,
    }
}

/// Median and MAD-derived sigma after two rounds of 3σ clipping.
///
/// The clipping matters: an unclipped MAD over a tile containing a bright star
/// still overestimates the noise enough to suppress nearby faint detections.
fn clipped_median_mad(values: &mut Vec<f32>) -> (f32, f32) {
    if values.is_empty() {
        return (0.0, 0.0);
    }
    let mut med = median_of(values);
    // 1.4826 converts MAD to a Gaussian-equivalent standard deviation.
    let mut sigma = mad_of(values, med) * 1.4826;

    for _ in 0..2 {
        if sigma <= 0.0 {
            break;
        }
        let lo = med - 3.0 * sigma;
        let hi = med + 3.0 * sigma;
        values.retain(|v| *v >= lo && *v <= hi);
        if values.is_empty() {
            break;
        }
        med = median_of(values);
        sigma = mad_of(values, med) * 1.4826;
    }
    (med, sigma.max(f32::EPSILON))
}

/// Median via quickselect — O(n) rather than the O(n log n) of a full sort,
/// which is worth it when this runs once per tile on a 26 MP frame.
///
/// Returns the upper of the two middle values for an even count, which is fine
/// for a background tile estimate.
pub(crate) fn median_of(values: &mut [f32]) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let mid = values.len() / 2;
    let (_, m, _) = values.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
    *m
}

pub(crate) fn mad_of(values: &[f32], median: f32) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let mut dev: Vec<f32> = values.iter().map(|v| (v - median).abs()).collect();
    median_of(&mut dev)
}

/// Percentile of an already-populated slice, by quickselect.
pub(crate) fn percentile_of(values: &mut [f32], p: f32) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let idx = ((values.len() - 1) as f32 * p).round() as usize;
    let (_, v, _) = values.select_nth_unstable_by(idx, |a, b| a.total_cmp(b));
    *v
}

/// Detect stars and measure each one.
pub fn detect_stars(plane: &Plane, bg: &Background, saturation: f32) -> Vec<Star> {
    let smoothed = smooth3x3(plane);
    let labels = label_blobs(&smoothed, bg);

    let mut blobs: Vec<Vec<usize>> = vec![Vec::new(); labels.count];
    for (i, &l) in labels.data.iter().enumerate() {
        if l > 0 {
            blobs[l - 1].push(i);
        }
    }

    // Measure the brightest blobs first so the cap keeps the best data.
    let mut candidates: Vec<(f32, usize)> = blobs
        .iter()
        .enumerate()
        .filter(|(_, px)| (MIN_BLOB_AREA..=MAX_BLOB_AREA).contains(&px.len()))
        .filter_map(|(i, px)| {
            let mut peak = f32::MIN;
            let mut touches_border = false;
            for &p in px {
                let x = p % plane.width;
                let y = p / plane.width;
                if x == 0 || y == 0 || x + 1 == plane.width || y + 1 == plane.height {
                    touches_border = true;
                    break;
                }
                peak = peak.max(plane.data[p]);
            }
            // A saturated core has a flat top, so its centroid and radius are
            // meaningless. A blob clipped by the frame edge is missing flux.
            if touches_border || peak >= saturation {
                return None;
            }
            let flux: f32 = px
                .iter()
                .map(|&p| plane.data[p] - bg.level_at(p % plane.width, p / plane.width))
                .sum();
            (flux > 0.0).then_some((flux, i))
        })
        .collect();

    candidates.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
    candidates.truncate(MAX_MEASURED_STARS);

    candidates
        .into_iter()
        .filter_map(|(_, i)| measure_star(plane, bg, &blobs[i]))
        .collect()
}

/// 3×3 binomial blur. Suppresses single hot pixels (which are otherwise
/// indistinguishable from faint stars at 5σ) and stabilises centroids, at a cost
/// of one cheap separable pass.
fn smooth3x3(plane: &Plane) -> Plane {
    let (w, h) = (plane.width, plane.height);
    if w < 3 || h < 3 {
        return plane.clone();
    }
    let mut tmp = vec![0.0f32; w * h];
    for y in 0..h {
        let row = y * w;
        tmp[row] = plane.data[row];
        for x in 1..w - 1 {
            tmp[row + x] =
                0.25 * plane.data[row + x - 1] + 0.5 * plane.data[row + x] + 0.25 * plane.data[row + x + 1];
        }
        tmp[row + w - 1] = plane.data[row + w - 1];
    }
    let mut out = vec![0.0f32; w * h];
    out[..w].copy_from_slice(&tmp[..w]);
    for y in 1..h - 1 {
        for x in 0..w {
            out[y * w + x] =
                0.25 * tmp[(y - 1) * w + x] + 0.5 * tmp[y * w + x] + 0.25 * tmp[(y + 1) * w + x];
        }
    }
    out[(h - 1) * w..].copy_from_slice(&tmp[(h - 1) * w..]);

    Plane {
        width: w,
        height: h,
        data: out,
        bin: plane.bin,
    }
}

struct Labels {
    data: Vec<usize>,
    count: usize,
}

/// Two-pass 8-connected component labelling with union-find.
///
/// Written out rather than pulled from `imageproc`, whose `region_labelling`
/// takes a `GrayImage` (8-bit) — converting a 16-bit astronomical frame down to
/// 8 bits before detection would throw away exactly the faint end we care about.
fn label_blobs(plane: &Plane, bg: &Background) -> Labels {
    let (w, h) = (plane.width, plane.height);
    let mut labels = vec![0usize; w * h];
    let mut parent: Vec<usize> = vec![0];

    fn find(parent: &mut Vec<usize>, mut x: usize) -> usize {
        while parent[x] != x {
            // Path halving: keeps the tree flat without a second traversal.
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }

    fn union(parent: &mut Vec<usize>, a: usize, b: usize) {
        let (ra, rb) = (find(parent, a), find(parent, b));
        if ra != rb {
            // Always point the higher label at the lower one, so the final
            // representative is the first label assigned in raster order and the
            // relabelling pass stays deterministic.
            let (lo, hi) = if ra < rb { (ra, rb) } else { (rb, ra) };
            parent[hi] = lo;
        }
    }

    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            if plane.data[i] <= bg.level_at(x, y) + DETECT_SIGMA * bg.sigma_at(x, y) {
                continue;
            }
            // Look at the already-visited half of the 8-neighbourhood.
            let mut best = 0usize;
            let mut neighbours = [0usize; 4];
            let mut n = 0;
            if y > 0 {
                for dx in [-1i64, 0, 1] {
                    let nx = x as i64 + dx;
                    if nx < 0 || nx >= w as i64 {
                        continue;
                    }
                    let l = labels[(y - 1) * w + nx as usize];
                    if l != 0 {
                        neighbours[n] = l;
                        n += 1;
                    }
                }
            }
            if x > 0 {
                let l = labels[i - 1];
                if l != 0 {
                    neighbours[n] = l;
                    n += 1;
                }
            }
            for &l in &neighbours[..n] {
                if best == 0 || l < best {
                    best = l;
                }
            }
            if best == 0 {
                parent.push(parent.len());
                best = parent.len() - 1;
            }
            labels[i] = best;
            for &l in &neighbours[..n] {
                union(&mut parent, best, l);
            }
        }
    }

    // Second pass: collapse to root labels and compact the numbering.
    let mut remap = vec![0usize; parent.len()];
    let mut count = 0usize;
    for l in labels.iter_mut() {
        if *l == 0 {
            continue;
        }
        let root = find(&mut parent, *l);
        if remap[root] == 0 {
            count += 1;
            remap[root] = count;
        }
        *l = remap[root];
    }

    Labels {
        data: labels,
        count,
    }
}

/// Measure one blob: centroid, second moments, then HFR over a proper aperture.
fn measure_star(plane: &Plane, bg: &Background, pixels: &[usize]) -> Option<Star> {
    let w = plane.width;

    let mut sum_w = 0.0f64;
    let mut sum_x = 0.0f64;
    let mut sum_y = 0.0f64;
    let mut peak = f32::MIN;

    for &p in pixels {
        let x = (p % w) as f64;
        let y = (p / w) as f64;
        let v = (plane.data[p] - bg.level_at(p % w, p / w)) as f64;
        if v <= 0.0 {
            continue;
        }
        peak = peak.max(plane.data[p]);
        sum_w += v;
        sum_x += v * x;
        sum_y += v * y;
    }
    if sum_w <= 0.0 {
        return None;
    }
    let cx = sum_x / sum_w;
    let cy = sum_y / sum_w;

    let mut mxx = 0.0f64;
    let mut myy = 0.0f64;
    let mut mxy = 0.0f64;
    for &p in pixels {
        let dx = (p % w) as f64 - cx;
        let dy = (p / w) as f64 - cy;
        let v = (plane.data[p] - bg.level_at(p % w, p / w)) as f64;
        if v <= 0.0 {
            continue;
        }
        mxx += v * dx * dx;
        myy += v * dy * dy;
        mxy += v * dx * dy;
    }
    mxx /= sum_w;
    myy /= sum_w;
    mxy /= sum_w;

    // Eigenvalues of the 2x2 second-moment matrix give the major/minor variances.
    let half_trace = (mxx + myy) / 2.0;
    let disc = (((mxx - myy) / 2.0).powi(2) + mxy * mxy).max(0.0).sqrt();
    let lam_max = half_trace + disc;
    let lam_min = (half_trace - disc).max(0.0);
    if lam_max <= 0.0 {
        return None;
    }

    let eccentricity = (1.0 - lam_min / lam_max).max(0.0).sqrt();
    // Gaussian-equivalent FWHM from the mean of the two variances.
    let sigma_mean = ((lam_max + lam_min) / 2.0).max(0.0).sqrt();
    let fwhm = 2.0 * (2.0f64 * std::f64::consts::LN_2).sqrt() * sigma_mean;

    // Too sharp to be a star: a hot pixel, a cosmic ray hit, or a single-pixel
    // sensor defect. See MIN_FWHM_PX.
    if fwhm < MIN_FWHM_PX {
        return None;
    }

    // HFR is measured over a circular aperture rather than over the thresholded
    // blob: the blob stops at 5σ, which truncates the PSF wings and would bias
    // HFR systematically low — and inconsistently so, since the truncation
    // point depends on the star's brightness.
    let radius = (3.0 * sigma_mean).ceil().clamp(3.0, 20.0);
    let (hfr, flux) = half_flux_radius(plane, bg, cx, cy, radius)?;

    Some(Star {
        x: cx as f32,
        y: cy as f32,
        flux: flux as f32,
        peak,
        hfr: hfr as f32,
        fwhm: fwhm as f32,
        eccentricity: eccentricity as f32,
    })
}

/// Flux-weighted mean radius within `radius` of the centroid.
///
/// This is the definition Ekos and N.I.N.A. use, deliberately: it means the HFR
/// shown here is directly comparable to the number the user watched during the
/// capture session, rather than a similar-looking quantity that disagrees by 20%.
fn half_flux_radius(
    plane: &Plane,
    bg: &Background,
    cx: f64,
    cy: f64,
    radius: f64,
) -> Option<(f64, f64)> {
    let (w, h) = (plane.width, plane.height);
    let x0 = ((cx - radius).floor().max(0.0)) as usize;
    let y0 = ((cy - radius).floor().max(0.0)) as usize;
    let x1 = ((cx + radius).ceil() as usize + 1).min(w);
    let y1 = ((cy + radius).ceil() as usize + 1).min(h);

    let mut sum_w = 0.0f64;
    let mut sum_wr = 0.0f64;
    for y in y0..y1 {
        for x in x0..x1 {
            let dx = x as f64 - cx;
            let dy = y as f64 - cy;
            let r = (dx * dx + dy * dy).sqrt();
            if r > radius {
                continue;
            }
            let v = (plane.at(x, y) - bg.level_at(x, y)) as f64;
            if v <= 0.0 {
                continue;
            }
            sum_w += v;
            sum_wr += v * r;
        }
    }
    (sum_w > 0.0).then(|| (sum_wr / sum_w, sum_w))
}

/// Run the whole measurement pipeline over one decoded frame.
pub fn measure(image: &Image, opts: &StatsOptions) -> FrameStats {
    let plane = to_plane(image, opts);
    let bg = estimate_background(&plane);

    let mut stats = FrameStats {
        detection_bin: plane.bin,
        background_median: bg.global_median,
        background_sigma: bg.global_sigma,
        ..Default::default()
    };

    // Whole-frame extremes come from the original data, not the decimated plane,
    // so saturation is counted on real samples.
    let mut min = f32::MAX;
    let mut max = f32::MIN;
    let mut sum = 0.0f64;
    for &v in &image.data {
        min = min.min(v);
        max = max.max(v);
        sum += v as f64;
    }

    let saturation = if is_normalised(image, max) {
        NORMALISED_SATURATION
    } else {
        opts.saturation_adu
            .unwrap_or_else(|| image.spec.saturation_value() as f32)
    };
    let saturated = image.data.iter().filter(|&&v| v >= saturation).count();
    stats.min_adu = if image.data.is_empty() { 0.0 } else { min };
    stats.max_adu = if image.data.is_empty() { 0.0 } else { max };
    stats.mean_adu = if image.data.is_empty() {
        0.0
    } else {
        (sum / image.data.len() as f64) as f32
    };
    stats.saturated_fraction = if image.data.is_empty() {
        0.0
    } else {
        saturated as f32 / image.data.len() as f32
    };

    let stars = detect_stars(&plane, &bg, saturation);
    stats.star_count = stars.len();

    if stars.len() >= MIN_STARS_FOR_STATS {
        let bin = plane.bin as f32;
        let mut hfrs: Vec<f32> = stars.iter().map(|s| s.hfr * bin).collect();
        let mut fwhms: Vec<f32> = stars.iter().map(|s| s.fwhm * bin).collect();
        let mut eccs: Vec<f32> = stars.iter().map(|s| s.eccentricity).collect();
        let mut peaks: Vec<f32> = stars.iter().map(|s| s.peak).collect();

        let hfr = median_of(&mut hfrs);
        let mad = {
            let mut dev: Vec<f32> = hfrs.iter().map(|v| (v - hfr).abs()).collect();
            median_of(&mut dev)
        };
        let fwhm = median_of(&mut fwhms);

        stats.hfr_px = Some(hfr);
        stats.hfr_mad_px = Some(mad);
        stats.fwhm_px = Some(fwhm);
        stats.fwhm_arcsec = opts.pixel_scale_asec.map(|s| fwhm * s as f32);
        stats.eccentricity = Some(median_of(&mut eccs));
        stats.eccentricity_p90 = Some(percentile_of(&mut eccs, 0.9));

        let peak = median_of(&mut peaks);
        if bg.global_sigma > 0.0 {
            stats.snr_estimate = Some((peak - bg.global_median) / bg.global_sigma);
        }
    }

    stats
}

// ── Thumbnails ───────────────────────────────────────────────────────────────

/// Options for the preview image.
#[derive(Debug, Clone, Copy)]
pub struct ThumbOptions {
    /// Longest edge of the output, in pixels.
    pub max_edge: u32,
    pub jpeg_quality: u8,
    /// `BOTTOM-UP` frames are stored with row 0 at the bottom and must be
    /// flipped so the preview matches what the user saw in their capture software.
    pub row_order: Option<RowOrder>,
    pub bayer: Option<BayerPattern>,
}

impl Default for ThumbOptions {
    fn default() -> Self {
        ThumbOptions {
            max_edge: 512,
            jpeg_quality: 82,
            row_order: None,
            bayer: None,
        }
    }
}

/// Render a stretched JPEG preview of a frame.
///
/// The stretch is the midtone-transfer-function autostretch that PixInsight
/// popularised: find the black point from the background statistics, then apply
/// a midtone transfer that lands the background at ~25% brightness. A plain
/// linear scale would render every deep-sky frame as near-black, since the
/// interesting signal occupies the bottom fraction of a percent of the range.
pub fn render_thumbnail(image: &Image, opts: &ThumbOptions) -> Result<Vec<u8>, ThumbError> {
    let plane = to_plane(
        image,
        &StatsOptions {
            bayer: opts.bayer,
            ..Default::default()
        },
    );
    if plane.width == 0 || plane.height == 0 {
        return Err(ThumbError::Empty);
    }

    let (tw, th) = fit_within(plane.width, plane.height, opts.max_edge as usize);
    let small = box_downsample(&plane, tw, th);

    // Normalise to 0..1 against the actual data range before stretching, so the
    // MTF parameters mean the same thing regardless of BITPIX.
    let mut sorted = small.clone();
    let lo = percentile_of(&mut sorted, 0.001);
    let hi = percentile_of(&mut sorted, 0.9999);
    let span = (hi - lo).max(f32::EPSILON);
    let mut norm: Vec<f32> = small.iter().map(|v| ((v - lo) / span).clamp(0.0, 1.0)).collect();

    let mut work = norm.clone();
    let median = median_of(&mut work);
    let mad = {
        let mut dev: Vec<f32> = norm.iter().map(|v| (v - median).abs()).collect();
        median_of(&mut dev) * 1.4826
    };

    // Black point 2.8 sigma below the background: low enough to keep faint
    // nebulosity, high enough to clip the noise floor flat.
    let shadows = (median - 2.8 * mad).clamp(0.0, 1.0);
    let target_bg = 0.25f32;
    let m = if median > shadows {
        mtf(target_bg, median - shadows)
    } else {
        0.5
    };

    for v in norm.iter_mut() {
        let x = ((*v - shadows) / (1.0 - shadows).max(f32::EPSILON)).clamp(0.0, 1.0);
        *v = mtf(m, x);
    }

    let flip = matches!(opts.row_order, Some(RowOrder::BottomUp));
    let mut pixels = vec![0u8; tw * th];
    for y in 0..th {
        let src_row = if flip { th - 1 - y } else { y };
        for x in 0..tw {
            pixels[y * tw + x] = (norm[src_row * tw + x] * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    let mut out = Vec::new();
    let mut encoder =
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, opts.jpeg_quality);
    encoder
        .encode(&pixels, tw as u32, th as u32, image::ExtendedColorType::L8)
        .map_err(|e| ThumbError::Encode(e.to_string()))?;
    Ok(out)
}

#[derive(Debug, thiserror::Error)]
pub enum ThumbError {
    #[error("image has no pixels")]
    Empty,
    #[error("JPEG encoding failed: {0}")]
    Encode(String),
}

/// Midtone transfer function. `m` is the midtone balance in (0,1): the input
/// value that maps to 0.5 on output.
#[inline]
fn mtf(m: f32, x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    if m <= 0.0 {
        return 1.0;
    }
    if m >= 1.0 {
        return 0.0;
    }
    ((m - 1.0) * x) / ((2.0 * m - 1.0) * x - m)
}

fn fit_within(w: usize, h: usize, max_edge: usize) -> (usize, usize) {
    if w <= max_edge && h <= max_edge {
        return (w.max(1), h.max(1));
    }
    let scale = max_edge as f64 / w.max(h) as f64;
    (
        ((w as f64 * scale).round() as usize).max(1),
        ((h as f64 * scale).round() as usize).max(1),
    )
}

/// Box-average downsample. Aliasing is irrelevant at thumbnail scale and a box
/// filter is one pass over the source; a Lanczos kernel would cost several times
/// as much for a difference nobody can see at 512 px.
fn box_downsample(plane: &Plane, tw: usize, th: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(tw * th);
    for ty in 0..th {
        let y0 = ty * plane.height / th;
        let y1 = (((ty + 1) * plane.height) / th).max(y0 + 1).min(plane.height);
        for tx in 0..tw {
            let x0 = tx * plane.width / tw;
            let x1 = (((tx + 1) * plane.width) / tw).max(x0 + 1).min(plane.width);
            let mut sum = 0.0f64;
            let mut n = 0usize;
            for y in y0..y1 {
                for x in x0..x1 {
                    sum += plane.at(x, y) as f64;
                    n += 1;
                }
            }
            out.push(if n > 0 { (sum / n as f64) as f32 } else { 0.0 });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fits::{BitPix, ImageSpec};

    fn spec(w: usize, h: usize) -> ImageSpec {
        ImageSpec {
            width: w,
            height: h,
            planes: 1,
            bitpix: BitPix::I16,
            bzero: 32768.0,
            bscale: 1.0,
        }
    }

    /// Synthesize a frame of Gaussian stars on a flat noisy background.
    ///
    /// `sigma_x`/`sigma_y` let a test build elongated stars to exercise the
    /// eccentricity path.
    fn synth(
        w: usize,
        h: usize,
        stars: &[(f32, f32, f32)],
        sigma_x: f32,
        sigma_y: f32,
        noise: f32,
    ) -> Image {
        let bg = 1000.0f32;
        let mut data = vec![bg; w * h];
        // Deterministic pseudo-noise: a real RNG would make failures
        // irreproducible, and this only needs to be uncorrelated with the stars.
        if noise > 0.0 {
            let mut seed = 0x2545F491u32;
            for v in data.iter_mut() {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let u = (seed >> 8) as f32 / 16777216.0; // 0..1
                *v += (u - 0.5) * 2.0 * noise;
            }
        }
        for &(sx, sy, amp) in stars {
            let radius = (4.0 * sigma_x.max(sigma_y)).ceil() as i64;
            for dy in -radius..=radius {
                for dx in -radius..=radius {
                    let x = sx as i64 + dx;
                    let y = sy as i64 + dy;
                    if x < 0 || y < 0 || x >= w as i64 || y >= h as i64 {
                        continue;
                    }
                    let fx = x as f32 + 0.5 - sx;
                    let fy = y as f32 + 0.5 - sy;
                    let e = -(fx * fx / (2.0 * sigma_x * sigma_x)
                        + fy * fy / (2.0 * sigma_y * sigma_y));
                    data[y as usize * w + x as usize] += amp * e.exp();
                }
            }
        }
        Image {
            spec: spec(w, h),
            data,
        }
    }

    fn grid_stars(w: usize, h: usize, step: usize) -> Vec<(f32, f32, f32)> {
        let mut v = Vec::new();
        let mut amp = 3000.0;
        for y in (step..h - step).step_by(step) {
            for x in (step..w - step).step_by(step) {
                v.push((x as f32 + 0.5, y as f32 + 0.5, amp));
                // Vary brightness so the flux-ordering and cap logic get exercised.
                amp = if amp > 1500.0 { amp - 120.0 } else { 3000.0 };
            }
        }
        v
    }

    #[test]
    fn background_recovers_the_true_level_despite_stars() {
        let img = synth(256, 256, &grid_stars(256, 256, 32), 2.0, 2.0, 20.0);
        let plane = to_plane(&img, &StatsOptions::default());
        let bg = estimate_background(&plane);
        assert!(
            (bg.global_median - 1000.0).abs() < 15.0,
            "background {} should be near 1000",
            bg.global_median
        );
        assert!(bg.global_sigma > 0.0);
    }

    #[test]
    fn background_follows_a_gradient() {
        // A strong left-to-right gradient, as light pollution produces. A single
        // global background would leave one side over- and the other
        // under-subtracted.
        let w = 256;
        let h = 256;
        let mut data = vec![0.0f32; w * h];
        for y in 0..h {
            for x in 0..w {
                data[y * w + x] = 500.0 + 4.0 * x as f32;
            }
        }
        let img = Image {
            spec: spec(w, h),
            data,
        };
        let plane = to_plane(&img, &StatsOptions::default());
        let bg = estimate_background(&plane);
        let left = bg.level_at(20, 128);
        let right = bg.level_at(230, 128);
        assert!(right - left > 700.0, "left {left} right {right}");
    }

    #[test]
    fn recovers_the_fwhm_of_synthetic_gaussian_stars() {
        // sigma = 2.0 px means FWHM = 2.3548 * 2 = 4.71 px.
        let img = synth(384, 384, &grid_stars(384, 384, 32), 2.0, 2.0, 10.0);
        let stats = measure(&img, &StatsOptions::default());

        assert!(stats.star_count > 50, "found {} stars", stats.star_count);
        let fwhm = stats.fwhm_px.expect("fwhm");
        let expected = 2.0 * (2.0f32 * std::f32::consts::LN_2).sqrt() * 2.0;
        assert!(
            (fwhm - expected).abs() / expected < 0.10,
            "fwhm {fwhm} vs expected {expected}"
        );
    }

    #[test]
    fn hfr_tracks_focus_monotonically() {
        // The property that actually matters for culling: a defocused frame must
        // report a larger HFR than a focused one.
        let sharp = measure(
            &synth(384, 384, &grid_stars(384, 384, 32), 1.5, 1.5, 10.0),
            &StatsOptions::default(),
        );
        let soft = measure(
            &synth(384, 384, &grid_stars(384, 384, 32), 3.0, 3.0, 10.0),
            &StatsOptions::default(),
        );
        assert!(
            soft.hfr_px.unwrap() > sharp.hfr_px.unwrap() * 1.4,
            "sharp {:?} soft {:?}",
            sharp.hfr_px,
            soft.hfr_px
        );
    }

    #[test]
    fn round_stars_have_low_eccentricity_and_trailed_stars_high() {
        let round = measure(
            &synth(384, 384, &grid_stars(384, 384, 32), 2.0, 2.0, 10.0),
            &StatsOptions::default(),
        );
        // ~2.7:1 elongation, as a tracking failure produces. Spaced more widely
        // than the round field so the elongated profiles do not run into each
        // other and get labelled as one blob.
        let trailed = measure(
            &synth(384, 384, &grid_stars(384, 384, 48), 4.0, 1.5, 10.0),
            &StatsOptions::default(),
        );
        assert!(
            round.eccentricity.unwrap() < 0.4,
            "round stars measured {:?}",
            round.eccentricity
        );
        assert!(
            trailed.eccentricity.unwrap() > 0.8,
            "trailed stars measured {:?}",
            trailed.eccentricity
        );
    }

    #[test]
    fn fwhm_in_arcseconds_uses_the_plate_scale() {
        let img = synth(384, 384, &grid_stars(384, 384, 32), 2.0, 2.0, 10.0);
        let stats = measure(
            &img,
            &StatsOptions {
                pixel_scale_asec: Some(2.0),
                ..Default::default()
            },
        );
        let px = stats.fwhm_px.unwrap();
        let asec = stats.fwhm_arcsec.unwrap();
        assert!((asec - px * 2.0).abs() < 1e-3);
    }

    #[test]
    fn a_cfa_frame_is_measured_on_the_decimated_plane_but_reported_in_full_pixels() {
        // Same star field, measured with and without CFA reduction. The reported
        // FWHM must agree, because the 2x decimation is undone on output.
        let stars = grid_stars(384, 384, 32);
        let img = synth(384, 384, &stars, 2.4, 2.4, 8.0);

        let mono = measure(&img, &StatsOptions::default());
        let cfa = measure(
            &img,
            &StatsOptions {
                bayer: Some(BayerPattern::RGGB),
                ..Default::default()
            },
        );

        assert_eq!(cfa.detection_bin, 2);
        assert_eq!(mono.detection_bin, 1);
        let a = mono.fwhm_px.unwrap();
        let b = cfa.fwhm_px.unwrap();
        assert!(
            (a - b).abs() / a < 0.25,
            "mono {a} vs cfa {b} should agree once rescaled"
        );
    }

    #[test]
    fn saturated_stars_are_excluded_from_the_measurement() {
        // A saturated core is flat-topped, so its width is meaningless. Feeding
        // one in must not move the median.
        let mut stars = grid_stars(384, 384, 32);
        let clean = measure(
            &synth(384, 384, &stars, 2.0, 2.0, 10.0),
            &StatsOptions::default(),
        );
        stars.push((200.5, 200.5, 200000.0));
        let with_hot = measure(
            &synth(384, 384, &stars, 2.0, 2.0, 10.0),
            &StatsOptions {
                saturation_adu: Some(60000.0),
                ..Default::default()
            },
        );
        assert!(
            (clean.fwhm_px.unwrap() - with_hot.fwhm_px.unwrap()).abs() < 0.3,
            "clean {:?} vs saturated {:?}",
            clean.fwhm_px,
            with_hot.fwhm_px
        );
    }

    #[test]
    fn a_starless_frame_reports_no_shape_metrics_rather_than_noise() {
        // A median over two or three chance detections is meaningless; the
        // contract is to report None, not a number that looks authoritative.
        let img = synth(128, 128, &[], 2.0, 2.0, 5.0);
        let stats = measure(&img, &StatsOptions::default());
        assert!(stats.star_count < MIN_STARS_FOR_STATS);
        assert_eq!(stats.hfr_px, None);
        assert_eq!(stats.fwhm_px, None);
        assert_eq!(stats.eccentricity, None);
        // Background statistics are still valid and still reported.
        assert!(stats.background_median > 0.0);
    }

    #[test]
    fn hot_pixels_do_not_register_as_stars() {
        // Single-pixel spikes are what the 3x3 smooth and the minimum-area
        // filter exist to reject.
        let w = 256;
        let h = 256;
        let mut img = synth(w, h, &[], 2.0, 2.0, 5.0);
        let mut seed = 12345u32;
        for _ in 0..300 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let i = (seed as usize) % (w * h);
            img.data[i] += 20000.0;
        }
        let stats = measure(&img, &StatsOptions::default());
        assert!(
            stats.star_count < 20,
            "hot pixels produced {} detections",
            stats.star_count
        );
    }

    #[test]
    fn adjacent_blobs_are_not_merged_by_the_union_find() {
        // Two well-separated stars must stay two components.
        let img = synth(128, 128, &[(40.5, 64.5, 5000.0), (88.5, 64.5, 5000.0)], 2.0, 2.0, 0.0);
        let plane = to_plane(&img, &StatsOptions::default());
        let bg = estimate_background(&plane);
        let stars = detect_stars(&plane, &bg, 1e9);
        assert_eq!(stars.len(), 2, "got {stars:?}");
        let mut xs: Vec<f32> = stars.iter().map(|s| s.x).collect();
        xs.sort_by(f32::total_cmp);
        assert!((xs[0] - 40.0).abs() < 1.0, "{xs:?}");
        assert!((xs[1] - 88.0).abs() < 1.0, "{xs:?}");
    }

    #[test]
    fn centroids_are_sub_pixel_accurate() {
        let img = synth(128, 128, &[(64.25, 32.75, 8000.0)], 2.0, 2.0, 0.0);
        let plane = to_plane(&img, &StatsOptions::default());
        let bg = estimate_background(&plane);
        let stars = detect_stars(&plane, &bg, 1e9);
        assert_eq!(stars.len(), 1);
        assert!((stars[0].x - 63.75).abs() < 0.25, "x = {}", stars[0].x);
        assert!((stars[0].y - 32.25).abs() < 0.25, "y = {}", stars[0].y);
    }

    #[test]
    fn saturated_fraction_and_extremes_come_from_the_original_data() {
        let mut img = synth(64, 64, &[], 2.0, 2.0, 0.0);
        img.data[0] = 65535.0;
        img.data[1] = 65535.0;
        let stats = measure(
            &img,
            &StatsOptions {
                saturation_adu: Some(65535.0),
                ..Default::default()
            },
        );
        assert_eq!(stats.max_adu, 65535.0);
        assert!((stats.saturated_fraction - 2.0 / 4096.0).abs() < 1e-6);
    }

    /// Siril and PixInsight write calibrated lights as floats in [0, 1]. The
    /// camera's ADU ceiling is meaningless there, so a clipped star must still
    /// be recognised as clipped.
    #[test]
    fn normalised_float_data_uses_a_unit_saturation_level() {
        let scale = 1.0 / 65535.0;
        let mut stars = grid_stars(384, 384, 32);
        let normalise = |mut img: Image| {
            img.spec.bitpix = BitPix::F32;
            img.spec.bzero = 0.0;
            for v in &mut img.data {
                *v = (*v * scale).min(1.0);
            }
            img
        };
        let opts = StatsOptions {
            saturation_adu: Some(65535.0),
            ..Default::default()
        };
        let clean = measure(&normalise(synth(384, 384, &stars, 2.0, 2.0, 10.0)), &opts);
        stars.push((200.5, 200.5, 200000.0));
        let clipped = measure(&normalise(synth(384, 384, &stars, 2.0, 2.0, 10.0)), &opts);
        assert!(clipped.saturated_fraction > 0.0);
        assert!(
            (clean.fwhm_px.unwrap() - clipped.fwhm_px.unwrap()).abs() < 0.3,
            "clean {:?} vs clipped {:?}",
            clean.fwhm_px,
            clipped.fwhm_px
        );
    }

    // ── Thumbnails ───────────────────────────────────────────────────────────

    #[test]
    fn thumbnail_is_a_valid_jpeg_of_the_right_size() {
        let img = synth(1024, 512, &grid_stars(1024, 512, 48), 2.0, 2.0, 20.0);
        let jpeg = render_thumbnail(&img, &ThumbOptions::default()).unwrap();
        assert!(jpeg.starts_with(&[0xFF, 0xD8]), "not a JPEG SOI marker");
        assert!(jpeg.len() > 500);

        let decoded = image::load_from_memory(&jpeg).unwrap();
        assert_eq!(decoded.width(), 512);
        assert_eq!(decoded.height(), 256);
    }

    #[test]
    fn autostretch_lifts_a_dark_frame_out_of_the_floor() {
        // A linear scaling of a typical deep-sky frame renders as near-black.
        // The MTF stretch must land the background well above zero.
        let img = synth(256, 256, &grid_stars(256, 256, 32), 2.0, 2.0, 30.0);
        let jpeg = render_thumbnail(&img, &ThumbOptions::default()).unwrap();
        let decoded = image::load_from_memory(&jpeg).unwrap().to_luma8();
        let mean: f64 =
            decoded.pixels().map(|p| p.0[0] as f64).sum::<f64>() / decoded.pixels().len() as f64;
        assert!(
            mean > 30.0 && mean < 200.0,
            "stretched mean brightness {mean} is out of a sensible range"
        );
    }

    #[test]
    fn bottom_up_frames_are_flipped_for_display() {
        // A frame that is bright at the top of the array. Read BOTTOM-UP, that
        // is the bottom of the sky image, so the preview must show it low.
        let w = 64;
        let h = 64;
        let mut data = vec![100.0f32; w * h];
        for y in 0..8 {
            for x in 0..w {
                data[y * w + x] = 30000.0;
            }
        }
        let img = Image {
            spec: spec(w, h),
            data,
        };

        let top_down = image::load_from_memory(
            &render_thumbnail(
                &img,
                &ThumbOptions {
                    row_order: Some(RowOrder::TopDown),
                    ..Default::default()
                },
            )
            .unwrap(),
        )
        .unwrap()
        .to_luma8();
        let bottom_up = image::load_from_memory(
            &render_thumbnail(
                &img,
                &ThumbOptions {
                    row_order: Some(RowOrder::BottomUp),
                    ..Default::default()
                },
            )
            .unwrap(),
        )
        .unwrap()
        .to_luma8();

        let h = top_down.height();
        assert!(top_down.get_pixel(32, 2).0[0] > top_down.get_pixel(32, h - 3).0[0]);
        assert!(bottom_up.get_pixel(32, h - 3).0[0] > bottom_up.get_pixel(32, 2).0[0]);
    }

    #[test]
    fn a_small_frame_is_not_upscaled() {
        let img = synth(100, 80, &[], 2.0, 2.0, 5.0);
        let jpeg = render_thumbnail(&img, &ThumbOptions::default()).unwrap();
        let decoded = image::load_from_memory(&jpeg).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (100, 80));
    }

    #[test]
    fn mtf_is_monotonic_and_pins_the_endpoints() {
        assert_eq!(mtf(0.25, 0.0), 0.0);
        assert_eq!(mtf(0.25, 1.0), 1.0);
        // m is by definition the input that maps to 0.5.
        assert!((mtf(0.25, 0.25) - 0.5).abs() < 1e-5);
        let mut prev = -1.0;
        for i in 0..=100 {
            let v = mtf(0.25, i as f32 / 100.0);
            assert!(v >= prev, "not monotonic at {i}");
            prev = v;
        }
    }
}
