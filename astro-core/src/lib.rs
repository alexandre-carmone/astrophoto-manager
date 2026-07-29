//! Shared domain logic for the astrophoto manager.
//!
//! Everything in here is pure: no database, no filesystem beyond what the caller
//! hands over as bytes. That is deliberate — the crate compiles to `wasm32` so
//! the frontend can share the API DTOs and render calibration match explanations
//! from typed structs instead of stringly-typed JSON, and it lets the FITS parser
//! and the matcher be unit-tested without standing anything up.
//!
//! Native-only pieces (the pixel pipeline: star detection, thumbnails) sit behind
//! the `native` feature so the wasm build doesn't drag in rayon or `image`.

/// Calibration parameters are shared with the frontend form; only the pixel work
/// inside is native.
pub mod calibrate;
pub mod calibration;
pub mod fits;
pub mod headers;
pub mod model;
/// Stacking parameters are shared with the frontend form; only the pixel work
/// inside is native.
pub mod stack;

#[cfg(feature = "native")]
pub mod stats;
