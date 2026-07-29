//! Database connection setup and the settings accessor.
//!
//! # Two pools, one writer
//!
//! SQLite in WAL mode allows any number of concurrent readers but exactly one
//! writer. Rather than let a pool of eight connections fight over that lock and
//! surface as `SQLITE_BUSY` under a heavy import, we open two pools: a reader
//! pool for queries, and a writer pool capped at a single connection. Write
//! contention then becomes a queue inside the process, which is both faster and
//! far easier to reason about than retry loops.

use std::path::Path;
use std::str::FromStr;

use anyhow::{Context, Result};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, SqlitePool};

/// Reader and writer pools over the same database file.
#[derive(Clone)]
pub struct Db {
    /// Concurrent reads.
    pub read: SqlitePool,
    /// Serialized writes — exactly one connection.
    pub write: SqlitePool,
}

impl Db {
    /// Open (creating if needed) the library database and run migrations.
    pub async fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating database directory {}", parent.display()))?;
        }

        let url = format!("sqlite://{}", path.display());
        let options = SqliteConnectOptions::from_str(&url)
            .with_context(|| format!("invalid database path {}", path.display()))?
            .create_if_missing(true)
            // WAL is what makes concurrent reads during an import possible at all.
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            // NORMAL rather than FULL: with WAL, NORMAL only risks losing the
            // last transactions on an OS crash, not corruption. For a media
            // library that trade is obviously worth the fsync savings on a
            // 500-file import.
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(std::time::Duration::from_secs(5));

        let write = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .context("opening the writer connection")?;

        // Migrations run on the writer, before any reader can observe a
        // half-built schema.
        sqlx::migrate!("../migrations")
            .run(&write)
            .await
            .context("running migrations")?;

        let read = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(options.read_only(false))
            .await
            .context("opening the reader pool")?;

        Ok(Db { read, write })
    }

    /// In-memory database for tests. Uses a shared cache so both pools see the
    /// same database; a plain `:memory:` would give every connection its own.
    #[cfg(test)]
    pub async fn open_in_memory() -> Result<Self> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")?
            .foreign_keys(true)
            .shared_cache(true);
        let write = SqlitePoolOptions::new()
            .max_connections(1)
            // Never reap the connection: dropping the last one destroys an
            // in-memory database.
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(options.clone())
            .await?;
        sqlx::migrate!("../migrations").run(&write).await?;
        Ok(Db {
            read: write.clone(),
            write,
        })
    }

    /// Read a `meta` value, parsed. Returns `default` when absent or unparseable
    /// — a corrupt settings row should not take the server down.
    pub async fn setting<T: FromStr>(&self, key: &str, default: T) -> T {
        let row = sqlx::query("SELECT value FROM meta WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.read)
            .await;
        match row {
            Ok(Some(r)) => r
                .try_get::<String, _>(0)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(default),
            _ => default,
        }
    }

    pub async fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO meta (key, value, updated_at)
             VALUES (?, ?, strftime('%Y-%m-%dT%H:%M:%fZ','now'))
             ON CONFLICT(key) DO UPDATE
               SET value = excluded.value, updated_at = excluded.updated_at",
        )
        .bind(key)
        .bind(value)
        .execute(&self.write)
        .await?;
        Ok(())
    }

    /// Load the calibration thresholds from `meta`, falling back to the
    /// compiled-in defaults for anything missing.
    pub async fn match_config(&self) -> astro_core::calibration::MatchConfig {
        use astro_core::calibration::MatchConfig;
        let d = MatchConfig::default();
        MatchConfig {
            dark_temp_tolerance_c: self
                .setting("dark_temp_tolerance_c", d.dark_temp_tolerance_c)
                .await,
            dark_temp_tolerance_derived_c: self
                .setting(
                    "dark_temp_tolerance_derived_c",
                    d.dark_temp_tolerance_derived_c,
                )
                .await,
            uncooled_temp_tolerance_c: self
                .setting("uncooled_temp_tolerance_c", d.uncooled_temp_tolerance_c)
                .await,
            dark_max_age_days: self.setting("dark_max_age_days", d.dark_max_age_days).await,
            dark_exposure_tolerance: self
                .setting("dark_exposure_tolerance", d.dark_exposure_tolerance)
                .await,
            flat_max_age_days: self.setting("flat_max_age_days", d.flat_max_age_days).await,
            flat_rotation_tolerance_deg: self
                .setting("flat_rotation_tolerance_deg", d.flat_rotation_tolerance_deg)
                .await,
            ..d
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn migrations_apply_and_seed_the_sentinel_rows() {
        let db = Db::open_in_memory().await.unwrap();

        // The 'None' filter must exist at id 1: flat matching joins on filter
        // equality, and a NULL filter would never match anything.
        let (id, norm): (i64, String) =
            sqlx::query_as("SELECT id, norm_name FROM filters WHERE id = 1")
                .fetch_one(&db.read)
                .await
                .unwrap();
        assert_eq!((id, norm.as_str()), (1, "NONE"));

        let (site_id,): (i64,) = sqlx::query_as("SELECT id FROM sites WHERE id = 1")
            .fetch_one(&db.read)
            .await
            .unwrap();
        assert_eq!(site_id, 1);
    }

    #[tokio::test]
    async fn identification_schema_is_in_place() {
        let db = Db::open_in_memory().await.unwrap();

        // The three tables the suggestion flow needs, proven by querying them
        // rather than by reading sqlite_master: a typo in a column name is the
        // failure that actually happens.
        for sql in [
            "SELECT id, designation, norm_key, rank FROM dso_catalog",
            "SELECT alias, catalog_id FROM dso_alias",
            "SELECT frame_id, catalog_id, target_id, source, score, alternatives, state
             FROM frame_target_suggestions",
            "SELECT solve_state, solver, solved_at FROM frames",
            "SELECT suggestion_state, suggestion_designation, suggestion_score
             FROM v_frames_full",
        ] {
            sqlx::query(sql).fetch_optional(&db.read).await.unwrap();
        }

        // A fresh catalogue version forces the first seed to run.
        assert_eq!(db.setting("dso_catalog_version", -1i64).await, 0);
        assert_eq!(db.setting("identify_min_score", 0.0).await, 0.25);
    }

    #[tokio::test]
    async fn stacking_schema_is_in_place() {
        let db = Db::open_in_memory().await.unwrap();

        for sql in [
            "SELECT stack_params_json, stack_job_id, stacker_version, bitpix,
                    bayer_pattern, row_order, rejected_sample_count, thumb_state
             FROM calibration_masters",
            "SELECT id, source_frame_id, path, content_hash, file_size, width_px,
                    height_px, bitpix, bayer_pattern, row_order, pedestal_adu,
                    dark_scale, flat_norm_value, background_median, cosmetic_fixed,
                    params_json, job_id, calibrator_version, is_superseded, created_at
             FROM calibrated_frames",
            "SELECT calibrated_id, role, master_id FROM calibrated_frame_masters",
            "SELECT params_json FROM ingest_jobs",
        ] {
            sqlx::query(sql).fetch_optional(&db.read).await.unwrap();
        }

        assert_eq!(db.setting("stacker_version", -1i64).await, 1);
        assert_eq!(db.setting("stack_min_frames", -1i64).await, 5);
        assert_eq!(db.setting("flat_min_divisor", 0.0).await, 0.05);
    }

    /// The asserted frame type from 0008, and the `schema_version` that says the
    /// whole chain ran. Kept with the newest migration rather than an older
    /// one, so adding a migration means touching the test that tracks it.
    #[tokio::test]
    async fn the_import_frame_type_override_is_in_place_and_constrained() {
        let db = Db::open_in_memory().await.unwrap();

        for frame_type in ["light", "dark", "flat", "bias", "darkflat"] {
            sqlx::query(
                "INSERT INTO ingest_jobs (kind, state, override_frame_type)
                 VALUES ('upload', 'queued', ?)",
            )
            .bind(frame_type)
            .execute(&db.write)
            .await
            .unwrap_or_else(|e| panic!("frame type {frame_type} was rejected: {e}"));
        }

        // NULL is the default and means "read it from the header".
        sqlx::query("INSERT INTO ingest_jobs (kind, state) VALUES ('scan', 'queued')")
            .execute(&db.write)
            .await
            .unwrap();

        // The CHECK is declared on an added column, which SQLite permits and
        // which no test would otherwise exercise.
        let bad = sqlx::query(
            "INSERT INTO ingest_jobs (kind, state, override_frame_type)
             VALUES ('upload', 'queued', 'master')",
        )
        .execute(&db.write)
        .await;
        assert!(bad.is_err(), "a nonsense frame type was accepted");

        assert_eq!(db.setting("schema_version", -1i64).await, 5);
    }

    #[tokio::test]
    async fn the_new_job_kinds_are_accepted_and_nonsense_still_is_not() {
        // The writable_schema edit in 0007 is the kind of change that can leave
        // the table describing one thing and enforcing another, so exercise the
        // constraint rather than trusting the DDL text.
        let db = Db::open_in_memory().await.unwrap();
        for kind in ["scan", "upload", "stack", "calibrate"] {
            sqlx::query("INSERT INTO ingest_jobs (kind, state) VALUES (?, 'queued')")
                .bind(kind)
                .execute(&db.write)
                .await
                .unwrap_or_else(|e| panic!("kind {kind} was rejected: {e}"));
        }
        assert!(
            sqlx::query("INSERT INTO ingest_jobs (kind, state) VALUES ('nonsense', 'queued')")
                .execute(&db.write)
                .await
                .is_err(),
            "the CHECK stopped being enforced"
        );
    }

    #[tokio::test]
    async fn a_master_in_use_cannot_be_deleted_out_from_under_a_calibrated_frame() {
        // ON DELETE RESTRICT is the whole reason retiring exists as a concept;
        // if it degraded to CASCADE the provenance would vanish silently.
        let db = Db::open_in_memory().await.unwrap();
        sqlx::query(
            "INSERT INTO cameras (id, name) VALUES (1, 'Test');
             INSERT INTO calibration_masters
                (id, master_type, path, content_hash, file_size, camera_id,
                 calib_sig, bin_x, bin_y, width_px, height_px)
             VALUES (1, 'bias', 'p.fits', 'h', 1, 1, 'sig', 1, 1, 10, 10);
             INSERT INTO sessions (id) VALUES (1);
             INSERT INTO frames
                (id, path, content_hash, file_size, frame_type, camera_id,
                 bin_x, bin_y, width_px, height_px, exposure_s, date_obs_utc)
             VALUES (1, 'f.fits', 'fh', 1, 'light', 1, 1, 1, 10, 10, 300,
                     '2026-07-21T21:04:11Z');
             INSERT INTO calibrated_frames
                (id, source_frame_id, path, content_hash, file_size, width_px,
                 height_px, bitpix, params_json, calibrator_version)
             VALUES (1, 1, 'c.fits', 'ch', 1, 10, 10, -32, '{}', 1);
             INSERT INTO calibrated_frame_masters (calibrated_id, role, master_id)
             VALUES (1, 'bias', 1);",
        )
        .execute(&db.write)
        .await
        .unwrap();

        assert!(
            sqlx::query("DELETE FROM calibration_masters WHERE id = 1")
                .execute(&db.write)
                .await
                .is_err(),
            "a master in use was deleted"
        );

        // Deleting the calibrated frame first releases it.
        sqlx::query("DELETE FROM calibrated_frames WHERE id = 1")
            .execute(&db.write)
            .await
            .unwrap();
        sqlx::query("DELETE FROM calibration_masters WHERE id = 1")
            .execute(&db.write)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn only_one_live_calibration_per_light() {
        let db = Db::open_in_memory().await.unwrap();
        sqlx::query(
            "INSERT INTO cameras (id, name) VALUES (1, 'Test');
             INSERT INTO frames
                (id, path, content_hash, file_size, frame_type, camera_id,
                 bin_x, bin_y, width_px, height_px, exposure_s, date_obs_utc)
             VALUES (1, 'f.fits', 'fh', 1, 'light', 1, 1, 1, 10, 10, 300,
                     '2026-07-21T21:04:11Z');
             INSERT INTO calibrated_frames
                (id, source_frame_id, path, content_hash, file_size, width_px,
                 height_px, bitpix, params_json, calibrator_version)
             VALUES (1, 1, 'a.fits', 'ah', 1, 10, 10, -32, '{}', 1);",
        )
        .execute(&db.write)
        .await
        .unwrap();

        let second = "INSERT INTO calibrated_frames
                (id, source_frame_id, path, content_hash, file_size, width_px,
                 height_px, bitpix, params_json, calibrator_version)
             VALUES (2, 1, 'b.fits', 'bh', 1, 10, 10, -32, '{}', 1)";
        assert!(
            sqlx::query(second).execute(&db.write).await.is_err(),
            "two live calibrations of one light"
        );

        // Superseding the first makes room, which is exactly how a recalibration
        // is meant to work.
        sqlx::query("UPDATE calibrated_frames SET is_superseded = 1 WHERE id = 1")
            .execute(&db.write)
            .await
            .unwrap();
        sqlx::query(second).execute(&db.write).await.unwrap();
    }

    #[tokio::test]
    async fn settings_round_trip_with_a_fallback() {
        let db = Db::open_in_memory().await.unwrap();
        assert_eq!(db.setting("flat_max_age_days", 99.0).await, 14.0);
        assert_eq!(db.setting("no_such_key", 42.0).await, 42.0);

        db.set_setting("flat_max_age_days", "21").await.unwrap();
        assert_eq!(db.setting("flat_max_age_days", 99.0).await, 21.0);
    }

    #[tokio::test]
    async fn match_config_reads_overrides_from_meta() {
        let db = Db::open_in_memory().await.unwrap();
        db.set_setting("dark_temp_tolerance_c", "0.5")
            .await
            .unwrap();
        let cfg = db.match_config().await;
        assert_eq!(cfg.dark_temp_tolerance_c, 0.5);
        // Unset keys keep their compiled default.
        assert_eq!(cfg.dark_scale_max_ratio, 4.0);
    }
}
