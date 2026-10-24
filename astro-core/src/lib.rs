//! Shared domain logic for the astrophoto manager.
//!
//! Everything in here is pure: no database, no filesystem beyond what the caller
//! hands over as bytes. That is deliberate — the crate compiles to `wasm32` so
//! the frontend deserializes the same master-suggestion types the server
//! serializes, and it lets the FITS parser and the matching rules be unit-tested
//! without standing anything up.
//!
//! Native-only pieces (the pixel work: star detection, thumbnails) sit behind
//! the `native` feature so the wasm build doesn't drag in `image`.

pub mod calibration;
pub mod fits;
pub mod headers;
pub mod model;

#[cfg(feature = "native")]
pub mod stats;
