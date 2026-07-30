# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

`README.md` is the product-level document: what the features are and *why* the
rules behave as they do. Read the "Notable decisions" section before changing
matching, ingest ordering, or anything touching FITS bytes. This file covers the
mechanics.

## Commands

All work goes through `just` (see `justfile`):

```sh
just check        # fast typecheck of all three crates (wasm target for astro-web)
just test         # cargo test for core + server, and astro-web on the host target
just build        # trunk build --release (frontend) + cargo build --release -p astro-server
just run          # build, then ./target/release/astro-server on :8090
just dev-wasm     # terminal 1: trunk watch
just dev-server   # terminal 2: cargo run -p astro-server -- --dist-dir astro-web/dist
just db-reset     # drop library/library.db (leaves imported FITS alone)
just astap-dev    # fetch astap_cli + d05 index into ~/astap for plate solving
```

A single test: `cargo test -p astro-core headers::tests::egain_is_never_mistaken_for_gain`, or
`cargo test -p astro-core --lib -- calibration::` for a module. `astro-web` tests
need an explicit host target: `cargo test -p astro-web --target x86_64-unknown-linux-gnu`
(the crate is wasm-only in the workspace default set).

`cargo build` at the root deliberately skips `astro-web` (`default-members` in
`Cargo.toml`); only Trunk builds it. All SQL is runtime `sqlx::query(...)` — there
are no `query!` macros, so no `DATABASE_URL` or `sqlx prepare` step exists.

Tests are `#[cfg(test)] mod tests` inline in the module they cover. Server tests
use `Db::open_in_memory()` (shared-cache SQLite, migrations applied).

## Architecture

Three crates, one binary. `astro-core` is pure and compiles to `wasm32`; that
constraint is load-bearing:

- **`astro-core`** — FITS parsing (`fits.rs`), header→field mapping with vendor
  quirks (`headers.rs`), the API DTOs (`model.rs`), the calibration scoring rules
  (`calibration.rs`), and the apply/stack parameter types. No DB, no filesystem.
  Pixel work (`stats.rs`, and the pixel halves of `calibrate.rs`/`stack.rs`) is
  behind the `native` feature so the wasm bundle drops rayon and `image`.
- **`astro-server`** — axum + tokio + sqlx. Ingest, resolution, jobs, HTTP API,
  and it also serves `astro-web/dist` as the router fallback.
- **`astro-web`** — Leptos CSR, built by Trunk, Tailwind v3 via the vendored
  `astro-web/bin/tailwindcss`. Depends on `astro-core` so a DTO change is a build
  error rather than a runtime surprise. Responses are handled as
  `serde_json::Value` except where real logic is shared (match explanations).

Server module map, roughly in pipeline order: `ingest.rs` (the state machine, by
far the largest module) → `resolve.rs` (lookup-or-create camera/train/session/
target/panel) → `library.rs` (where the file goes) → `matcher.rs` (feeds
`astro_core::calibration` candidates and persists verdicts) → `stackjob.rs`
(groups → masters), `calibratejob.rs` (masters → calibrated lights),
`masterimport.rs` (externally-built masters and session-to-session copies, the
other door into `calibration_masters`). Sideways: `solver.rs` (ASTAP), `catalog.rs` +
`identify.rs` (field suggestions), `export.rs` (streamed session zip),
`trash.rs`, `frameset.rs` (mmap-backed `FrameSource` for the stacker).

Every module has a `//!` header explaining the design decision it encodes. They
are accurate and are the fastest way in — read the header before the code.

## Invariants worth knowing before editing

- **`migrations/0001_initial.sql` is the schema documentation.** Heavily
  commented; start there for the data model. Later migrations use
  `PRAGMA writable_schema` + `UPDATE sqlite_master SET sql = ...` to relax
  constraints without rebuilding tables — that is legal only when the physical
  column order is unchanged, so preserve column order exactly when following the
  pattern.
- **`frames.calib_sig` is a STORED generated column** whose expression must stay
  byte-identical to `CalibSignature::to_key()` in `astro-core`. Changing one
  without the other silently breaks all calibration matching.
- **One writer.** `Db` holds two pools: `read` (8 connections) and `write`
  (exactly 1). Never hold a write transaction across pixel work or file IO — the
  single writer connection blocks the whole process.
- **Calibration is session-owned (migration `0011`).** Every `calibration_groups`
  row and every `calibration_masters` row carries a `session_id`, and three places
  have to keep agreeing about it: `ingest::upsert_calibration_group` stamps it,
  `astro_core::calibration::check_session` refuses a candidate from another session
  for every role, and `library::master_path` files the file inside that session's
  directory. Reuse across sessions is `masterimport::copy_into_session` — a real
  file with `SESSION`/`MSTRCOPY`/`COPYHASH` stamped into its header via
  `fits::restamp_header` — never a shared row, and `matcher::assign_manual` refuses
  a cross-session pin so the rule cannot be clicked away.
- **`content_hash` is the identity.** `library::frame_path` and
  `library::thumb_path` both derive from it, so no code may modify a FITS file in
  place (this is why the solver writes a sidecar and calibration writes to a
  parallel `calibrated/` tree).
- **Ingest commits the row before materializing the file** (`materialized = 0`);
  `ingest::reconcile` cleans up at startup. `stackjob` intentionally does the
  reverse. Both orderings are argued for in the module headers.
- **Version constants mark work stale rather than migrating:** `MATCHER_VERSION`,
  `DETECTOR_VERSION`, `STACKER_VERSION`, `CALIBRATOR_VERSION`, `CATALOG_VERSION`.
  Bump the relevant one when its logic changes.
- **Masters and calibrated frames must stay deterministic** — nothing written into
  a derived header may read the clock, or the `content_hash` UNIQUE constraint
  stops meaning "already built".
- Session directories are named by session **id** only; metadata edits must never
  become bulk file moves.
- Tuning thresholds (temperature tolerance, flat age limit, clustering fraction,
  identification confidence, trash retention) live in the `meta` table, not in
  code. Config knobs are clap flags with `ASTRO_*` env equivalents in
  `astro-server/src/config.rs`.
- `astro-server/data/dso.tsv` is generated by `scripts/build_dso_catalog.py`
  (`just dso-catalog`) and committed on purpose: builds and tests never hit the
  network.
