//! Domain vocabulary shared by the server, the database layer and the frontend.
//!
//! These types are the API contract. Because `astro-web` depends on this crate,
//! a change here breaks the frontend build rather than producing a runtime
//! surprise in the browser.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// What a header says a frame is.
///
/// Only [`FrameType::Light`] is archived — the library stores lights that were
/// calibrated elsewhere. The other variants exist because headers name them,
/// and a raw dark or flat swept up by a folder scan has to be recognised to be
/// turned away with a reason rather than filed as a light.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FrameType {
    Light,
    Dark,
    Flat,
    Bias,
    DarkFlat,
}

impl FrameType {
    pub fn as_str(self) -> &'static str {
        match self {
            FrameType::Light => "light",
            FrameType::Dark => "dark",
            FrameType::Flat => "flat",
            FrameType::Bias => "bias",
            FrameType::DarkFlat => "darkflat",
        }
    }

    /// True for the types a light frame is calibrated *with*.
    pub fn is_calibration(self) -> bool {
        !matches!(self, FrameType::Light)
    }
}

impl fmt::Display for FrameType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FrameType {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "light" => Ok(FrameType::Light),
            "dark" => Ok(FrameType::Dark),
            "flat" => Ok(FrameType::Flat),
            "bias" => Ok(FrameType::Bias),
            "darkflat" => Ok(FrameType::DarkFlat),
            other => Err(ParseEnumError {
                kind: "FrameType",
                value: other.to_string(),
            }),
        }
    }
}

/// The masters the library keeps.
///
/// Bias and dark only: both describe the camera, so one master serves every
/// night and every target shot with the same settings. A flat describes one
/// night's optics and is applied before the lights arrive, so it is not kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MasterType {
    Bias,
    Dark,
}

impl MasterType {
    pub fn as_str(self) -> &'static str {
        match self {
            MasterType::Bias => "bias",
            MasterType::Dark => "dark",
        }
    }

    pub const ALL: [MasterType; 2] = [MasterType::Bias, MasterType::Dark];
}

impl fmt::Display for MasterType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MasterType {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "bias" => Ok(MasterType::Bias),
            "dark" => Ok(MasterType::Dark),
            other => Err(ParseEnumError {
                kind: "MasterType",
                value: other.to_string(),
            }),
        }
    }
}

/// Where a frame's sky coordinates came from. Only [`CoordSource::Wcs`] is
/// trustworthy enough to drive mosaic panel clustering on its own — the others
/// are the mount's idea of where it was pointing, which can be arcminutes off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CoordSource {
    /// Plate-solved WCS (`CRVAL1`/`CRVAL2`). Authoritative.
    Wcs,
    /// Decimal `RA`/`DEC` cards written by the capture software.
    RaDec,
    /// Sexagesimal `OBJCTRA`/`OBJCTDEC`.
    Objct,
    /// Set by hand in the UI.
    User,
    #[default]
    None,
}

impl CoordSource {
    pub fn as_str(self) -> &'static str {
        match self {
            CoordSource::Wcs => "wcs",
            CoordSource::RaDec => "radec",
            CoordSource::Objct => "objct",
            CoordSource::User => "user",
            CoordSource::None => "none",
        }
    }

    /// Whether these coordinates are precise enough to cluster mosaic panels by.
    pub fn is_reliable(self) -> bool {
        matches!(self, CoordSource::Wcs | CoordSource::User)
    }
}

/// Which temperature reading a frame's or master's temperature came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TempSource {
    /// A real `SET-TEMP` card — the cooler's setpoint.
    Set,
    /// Only `CCD-TEMP` was written. Dark matching rounds it into a pseudo
    /// setpoint and widens its tolerance.
    Ccd,
    User,
    #[default]
    None,
}

impl TempSource {
    pub fn as_str(self) -> &'static str {
        match self {
            TempSource::Set => "set",
            TempSource::Ccd => "ccd",
            TempSource::User => "user",
            TempSource::None => "none",
        }
    }
}

impl FromStr for TempSource {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "set" => Ok(TempSource::Set),
            "ccd" => Ok(TempSource::Ccd),
            "user" => Ok(TempSource::User),
            "none" => Ok(TempSource::None),
            other => Err(ParseEnumError {
                kind: "TempSource",
                value: other.to_string(),
            }),
        }
    }
}

/// FITS row ordering. Ekos/INDI writes `BOTTOM-UP`, N.I.N.A. writes `TOP-DOWN`.
/// This affects thumbnail orientation *and* the effective Bayer pattern — a
/// vertical flip swaps RGGB↔GBRG.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING-KEBAB-CASE")]
pub enum RowOrder {
    BottomUp,
    TopDown,
}

impl RowOrder {
    pub fn as_str(self) -> &'static str {
        match self {
            RowOrder::BottomUp => "BOTTOM-UP",
            RowOrder::TopDown => "TOP-DOWN",
        }
    }
}

impl FromStr for RowOrder {
    type Err = ParseEnumError;

    /// Accepts both the FITS spelling and the stored one, since this parses
    /// header cards and database columns alike.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_uppercase().as_str() {
            "BOTTOM-UP" | "BOTTOMUP" => Ok(RowOrder::BottomUp),
            "TOP-DOWN" | "TOPDOWN" => Ok(RowOrder::TopDown),
            other => Err(ParseEnumError {
                kind: "RowOrder",
                value: other.to_string(),
            }),
        }
    }
}

/// Colour filter array layout as written in `BAYERPAT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BayerPattern {
    RGGB,
    BGGR,
    GRBG,
    GBRG,
}

impl BayerPattern {
    pub fn as_str(self) -> &'static str {
        match self {
            BayerPattern::RGGB => "RGGB",
            BayerPattern::BGGR => "BGGR",
            BayerPattern::GRBG => "GRBG",
            BayerPattern::GBRG => "GBRG",
        }
    }

    /// The pattern as seen after flipping the image vertically. Needed because
    /// row order and CFA layout interact: reading a BOTTOM-UP frame top-down
    /// shifts the mosaic by one row.
    pub fn flipped_vertically(self) -> Self {
        match self {
            BayerPattern::RGGB => BayerPattern::GBRG,
            BayerPattern::GBRG => BayerPattern::RGGB,
            BayerPattern::BGGR => BayerPattern::GRBG,
            BayerPattern::GRBG => BayerPattern::BGGR,
        }
    }
}

impl FromStr for BayerPattern {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_uppercase().as_str() {
            "RGGB" => Ok(BayerPattern::RGGB),
            "BGGR" => Ok(BayerPattern::BGGR),
            "GRBG" => Ok(BayerPattern::GRBG),
            "GBRG" => Ok(BayerPattern::GBRG),
            other => Err(ParseEnumError {
                kind: "BayerPattern",
                value: other.to_string(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseEnumError {
    pub kind: &'static str,
    pub value: String,
}

impl fmt::Display for ParseEnumError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} is not a valid {}", self.value, self.kind)
    }
}

impl std::error::Error for ParseEnumError {}

/// Angle helpers used by mosaic clustering and target cone matching.
pub mod angle {
    /// Angular separation between two sky positions, in degrees.
    ///
    /// Uses the chord-length form (`2·asin(|u−v|/2)`) rather than the spherical
    /// law of cosines: `acos` loses catastrophic precision for the small angles
    /// that actually matter here (panel offsets are a fraction of a degree).
    pub fn separation_deg(ra1: f64, dec1: f64, ra2: f64, dec2: f64) -> f64 {
        let (x1, y1, z1) = to_unit_vector(ra1, dec1);
        let (x2, y2, z2) = to_unit_vector(ra2, dec2);
        let dx = x1 - x2;
        let dy = y1 - y2;
        let dz = z1 - z2;
        let chord = (dx * dx + dy * dy + dz * dz).sqrt();
        2.0 * (chord / 2.0).clamp(-1.0, 1.0).asin() * 180.0 / std::f64::consts::PI
    }

    pub fn to_unit_vector(ra_deg: f64, dec_deg: f64) -> (f64, f64, f64) {
        let ra = ra_deg.to_radians();
        let dec = dec_deg.to_radians();
        (dec.cos() * ra.cos(), dec.cos() * ra.sin(), dec.sin())
    }

    /// Plate scale in arcseconds per pixel.
    ///
    /// `206.265` is the small-angle conversion (arcsec per radian / 1000) that
    /// falls out of `atan(pixel_size_mm / focal_length_mm)`.
    pub fn pixel_scale_asec(pixel_size_um: f64, binning: u32, focal_length_mm: f64) -> Option<f64> {
        if focal_length_mm <= 0.0 || pixel_size_um <= 0.0 {
            return None;
        }
        Some(206.265 * pixel_size_um * binning as f64 / focal_length_mm)
    }

    /// Inverse of [`pixel_scale_asec`] — recover focal length from a plate solve.
    /// Preferred over the `FOCALLEN` card, which is typically the nominal
    /// focal length with any reducer ignored.
    pub fn focal_length_from_scale(
        pixel_size_um: f64,
        binning: u32,
        scale_asec: f64,
    ) -> Option<f64> {
        if scale_asec <= 0.0 || pixel_size_um <= 0.0 {
            return None;
        }
        Some(206.265 * pixel_size_um * binning as f64 / scale_asec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separation_is_symmetric_and_small_angle_accurate() {
        // Two points 1 arcsec apart in declination at the celestial equator.
        let one_arcsec = 1.0 / 3600.0;
        let d = angle::separation_deg(10.0, 0.0, 10.0, one_arcsec);
        assert!(
            (d - one_arcsec).abs() < 1e-9,
            "expected ~1 arcsec, got {d} deg"
        );
        // Symmetry.
        let r = angle::separation_deg(10.0, one_arcsec, 10.0, 0.0);
        assert!((d - r).abs() < 1e-12);
    }

    #[test]
    fn separation_handles_ra_wraparound() {
        let d = angle::separation_deg(359.9, 0.0, 0.1, 0.0);
        assert!((d - 0.2).abs() < 1e-9, "expected 0.2 deg, got {d}");
    }

    #[test]
    fn separation_at_the_pole_collapses() {
        // Any two RAs at dec +90 are the same point.
        let d = angle::separation_deg(0.0, 90.0, 180.0, 90.0);
        assert!(d < 1e-9, "expected 0, got {d}");
    }

    #[test]
    fn pixel_scale_round_trips() {
        // ASI2600 (3.76 um) on a 500 mm scope: ~1.55 arcsec/px.
        let s = angle::pixel_scale_asec(3.76, 1, 500.0).unwrap();
        assert!((s - 1.551).abs() < 0.01, "got {s}");
        let f = angle::focal_length_from_scale(3.76, 1, s).unwrap();
        assert!((f - 500.0).abs() < 1e-6);
    }

    #[test]
    fn bayer_flip_is_an_involution() {
        for p in [
            BayerPattern::RGGB,
            BayerPattern::BGGR,
            BayerPattern::GRBG,
            BayerPattern::GBRG,
        ] {
            assert_eq!(p.flipped_vertically().flipped_vertically(), p);
        }
    }
}
