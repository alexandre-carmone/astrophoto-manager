# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

`README.md` is the product-level document: what the features are and *why* the
rules behave as they do. Read the "Notable decisions" section before changing
what ingest archives or skips, master matching, ingest ordering, or anything
touching FITS bytes. This file covers the mechanics.

The product in one paragraph: the library archives **calibrated light frames**
(calibrated beforehand in Siril/PixInsight/N.I.N.A. — there is no stacking or
calibration code here) and keeps a **shared library of master bias and master
darks**. Raw frames of any kind and master flats are never stored; ingest skips
them with a reason. A **project** is a (target, optical train) pair.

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

- **`astro-core`** — FITS reading (`fits.rs`, read-only), header→field mapping
  with vendor quirks plus the archive/skip decision and calibration evidence
  (`headers.rs`), domain enums (`model.rs`), and the bias/dark matching rules
  with their wire types (`calibration.rs`). No DB, no filesystem. Pixel work
  (`stats.rs`) is behind the `native` feature so the wasm bundle drops `image`.
- **`astro-server`** — axum + tokio + sqlx. Ingest, resolution, jobs, HTTP API,
  and it also serves `astro-web/dist` as the router fallback.
- **`astro-web`** — Leptos CSR, built by Trunk, Tailwind v3 via the vendored
  `astro-web/bin/tailwindcss`. Responses are handled as `serde_json::Value`
  except the master suggestions, which deserialize into
  `astro_core::calibration::SuggestResponse` — the type the server serialized.
  Tabs link to each other through the `Nav` context in `components/common.rs`.

Server module map, roughly in pipeline order: `ingest.rs` (the state machine, by
far the largest module) → `resolve.rs` (lookup-or-create camera/train/session/
target/panel) → `library.rs` (where the file goes). Masters: `masterimport.rs`
(the only door into `masters`) and `suggest.rs` (which master fits a session,
project, frame or typed-in profile — computed on demand, never stored).
Sideways: `solver.rs` (ASTAP), `catalog.rs` + `identify.rs` (field suggestions),
`export.rs` (streamed session zip), `trash.rs`.

Every module has a `//!` header explaining the design decision it encodes. They
are accurate and are the fastest way in — read the header before the code.

## Invariants worth knowing before editing

- **`migrations/0001_initial.sql` is the schema documentation.** Heavily
  commented; start there for the data model. It replaced eleven migrations when
  the library stopped archiving raw frames, so it is the whole schema; schema
  changes from here on are new numbered migrations (0001 is frozen once a library
  exists — editing it changes its checksum, and `db.rs` then refuses the database
  and points at `just db-reset`). To relax a constraint without rebuilding a
  table, `PRAGMA writable_schema` + `UPDATE sqlite_master SET sql = ...` is legal
  only when the physical column order is unchanged; preserve it exactly.
- **A database from the raw-frame era is refused, not migrated.**
  `db::refuse_incompatible` runs before the migrator: legacy tables
  (`calibration_groups`, `calibration_masters`, `calibrated_frames`) or unknown
  applied migrations produce a plain-language error; a changed checksum produces
  "`just db-reset`".
- **`calib_sig` is a STORED generated column on both `frames` and `masters`,**
  over identically named columns, and both expressions must stay byte-identical
  to `CalibSignature::to_key()` in `astro-core`. Three copies of one format;
  changing one silently makes every master suggestion come back empty
  (`db::tests::both_generated_signatures_equal_the_rust_key` guards it).
- **Projects are pairs, kept by triggers.** A project is `(target_id,
  optical_train_id)`; frames carry no `project_id`. The triggers
  `trg_frames_project_ai`/`_au` insert the project row on frame insert and on
  updates of `target_id`, `optical_train_id` or `deleted_at`. Never write
  `INSERT OR REPLACE INTO frames` — it would override the triggers' `OR IGNORE`
  and delete-and-reinsert rows. Train merges re-home projects explicitly
  (`api::merge_trains`).
- **One writer.** `Db` holds two pools: `read` (8 connections) and `write`
  (exactly 1). Never hold a write transaction across pixel work or file IO — the
  single writer connection blocks the whole process.
- **Masters belong to no session.** They live in `data/masters/<type>/<camera>/
  <settings>/`, bias and dark only (the schema's CHECK refuses anything else, and
  `masterimport` refuses a master flat with the reason). Which master fits is
  `suggest.rs` + `astro_core::calibration::rank` at request time — nothing is
  persisted, so there is no matcher version and nothing to re-run.
- **What ingest archives is decided in one place:** `headers::archive_decision`
  (skip list → masters → raw calibration frames → stacks → image cubes →
  otherwise a light, even with no `IMAGETYP`). Master detection has to come
  before the light default. Skipped files are never deleted by `delete_source`.
  `headers::calibration_evidence` feeds the "looks uncalibrated" warning, which
  is a warning plus `frames.looks_uncalibrated`, never a refusal.
- **`content_hash` is the identity.** `library::frame_path` and
  `library::thumb_path` both derive from it, so no code may modify a FITS file in
  place (this is why the solver writes a sidecar). Nothing in the library writes
  FITS at all.
- **Ingest commits the row before materializing the file** (`materialized = 0`);
  `ingest::reconcile` cleans up at startup. Master import does the reverse (file,
  then row, removing the file if the row fails) — both argued for in the module
  headers.
- **Version constants mark work stale rather than migrating:** `DETECTOR_VERSION`,
  `CATALOG_VERSION`. Bump the relevant one when its logic changes.
- Session directories are named by session **id** only; metadata edits must never
  become bulk file moves. Changing a frame's target, panel, filter, train or
  session does move its file (`api::relocate_frame`).
- Tuning thresholds (dark temperature tolerances and age limit, exposure
  tolerance and scaling bounds, clustering fraction, identification confidence,
  trash retention) live in the `meta` table, not in code. Config knobs are clap flags with `ASTRO_*` env equivalents in
  `astro-server/src/config.rs`.
- `astro-server/data/dso.tsv` is generated by `scripts/build_dso_catalog.py`
  (`just dso-catalog`) and committed on purpose: builds and tests never hit the
  network.
