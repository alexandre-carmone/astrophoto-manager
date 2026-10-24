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

use anyhow::{Context, Result, bail};
use sqlx::migrate::Migrator;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, SqlitePool};

static MIGRATOR: Migrator = sqlx::migrate!("../migrations");

/// Tables only a library from the raw-frame era has.
const LEGACY_TABLES: &[&str] = &[
    "calibration_groups",
    "calibration_masters",
    "calibrated_frames",
];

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
        // half-built schema — and only once it is clear the file is not a
        // library this version cannot read.
        refuse_incompatible(&write, path).await?;
        MIGRATOR.run(&write).await.context("running migrations")?;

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
        MIGRATOR.run(&write).await?;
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

    /// Load the master-matching thresholds from `meta`, falling back to the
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
            dark_scale_min_ratio: self
                .setting("dark_scale_min_ratio", d.dark_scale_min_ratio)
                .await,
            dark_scale_max_ratio: self
                .setting("dark_scale_max_ratio", d.dark_scale_max_ratio)
                .await,
        }
    }
}

/// Refuse a database this version cannot use, in words, before migrating.
///
/// Two cases. A library from before the rework — raw frames, calibration
/// groups, session-owned masters — has no migration path: its raw frames have
/// no place in a library of calibrated lights, so it is turned away with what
/// to do instead of sqlx's "migration 2 was previously applied but is
/// missing". And a development database whose `0001` has since been edited
/// fails the checksum, which is just as cryptic and has a one-line fix.
async fn refuse_incompatible(pool: &SqlitePool, path: &Path) -> Result<()> {
    let mut legacy = false;
    for table in LEGACY_TABLES {
        let found: Option<(String,)> =
            sqlx::query_as("SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?")
                .bind(table)
                .fetch_optional(pool)
                .await?;
        legacy |= found.is_some();
    }

    let has_history: Option<(String,)> = sqlx::query_as(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_optional(pool)
    .await?;
    let mut drifted = None;
    if has_history.is_some() {
        let applied: Vec<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations ORDER BY version")
                .fetch_all(pool)
                .await?;
        for (version, checksum) in applied {
            match MIGRATOR.iter().find(|m| m.version == version) {
                None => legacy = true,
                Some(m) if m.checksum.as_ref() != checksum.as_slice() => {
                    drifted.get_or_insert(version);
                }
                Some(_) => {}
            }
        }
    }

    if legacy {
        bail!(
            "{} was created by an earlier version of Astrophoto Manager, which archived \
             raw frames and built masters itself. This version keeps only calibrated lights \
             and a shared library of master bias and darks, and there is no migration between \
             the two.\n\
             Stop the server, move library.db (with its -wal and -shm files), data/ and \
             thumbs/ out of the library root, and start again with an empty library. Then \
             calibrate your raw frames in Siril, PixInsight or N.I.N.A. and import the \
             results, and import your master bias and darks on the Masters page.",
            path.display()
        );
    }
    if let Some(version) = drifted {
        bail!(
            "{}: migration {version} has changed since this database was created. A \
             development database cannot follow an edited migration; delete it with \
             `just db-reset` (imported files are left alone) and restart.",
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn migrations_apply_and_seed_the_sentinel_rows() {
        let db = Db::open_in_memory().await.unwrap();

        // The 'None' filter must exist at id 1: lights are grouped by filter,
        // and a NULL filter would never group with anything.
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

    /// The generated `calib_sig` on frames and on masters must both equal
    /// `CalibSignature::to_key()`. Three copies of one expression, and the only
    /// symptom of drift is that nothing ever matches.
    #[tokio::test]
    async fn both_generated_signatures_equal_the_rust_key() {
        use astro_core::calibration::CalibSignature;
        let db = Db::open_in_memory().await.unwrap();
        sqlx::query(
            "INSERT INTO cameras (id, name) VALUES (1, 'Test');
             INSERT INTO telescopes (id, name) VALUES (1, 'Scope');
             INSERT INTO optical_trains (id, name, telescope_id, camera_id, signature)
             VALUES (1, 'T', 1, 1, 'T1|C1');
             INSERT INTO frames
                (id, path, content_hash, file_size, camera_id, optical_train_id,
                 bin_x, bin_y, width_px, height_px, exposure_s, date_obs_utc,
                 gain, offset_adu, readout_mode)
             VALUES (1, 'a.fits', 'a', 1, 1, 1, 2, 2, 3000, 2000, 300,
                     '2026-07-21T21:04:11Z', 100, 30, 'HCG'),
                    (2, 'b.fits', 'b', 1, 1, 1, 1, 1, 6000, 4000, 300,
                     '2026-07-21T21:04:11Z', NULL, NULL, NULL);
             INSERT INTO masters
                (id, master_type, path, content_hash, file_size, camera_id,
                 bin_x, bin_y, width_px, height_px, gain, offset_adu, readout_mode)
             VALUES (1, 'bias', 'm.fits', 'm', 1, 1, 2, 2, 3000, 2000, 100, 30, 'HCG'),
                    (2, 'bias', 'n.fits', 'n', 1, 1, 1, 1, 6000, 4000, NULL, NULL, NULL);",
        )
        .execute(&db.write)
        .await
        .unwrap();

        let known = CalibSignature {
            camera_id: 1,
            bin_x: 2,
            bin_y: 2,
            gain: Some(100),
            offset_adu: Some(30),
            width_px: 3000,
            height_px: 2000,
            readout_mode: Some("HCG".into()),
        };
        let unknown = CalibSignature {
            camera_id: 1,
            bin_x: 1,
            bin_y: 1,
            gain: None,
            offset_adu: None,
            width_px: 6000,
            height_px: 4000,
            readout_mode: None,
        };
        for (id, sig) in [(1, &known), (2, &unknown)] {
            for table in ["frames", "masters"] {
                let (got,): (String,) =
                    sqlx::query_as(&format!("SELECT calib_sig FROM {table} WHERE id = ?"))
                        .bind(id)
                        .fetch_one(&db.read)
                        .await
                        .unwrap();
                assert_eq!(got, sig.to_key(), "{table} #{id}");
            }
        }
    }

    #[tokio::test]
    async fn the_masters_table_enforces_the_physics() {
        let db = Db::open_in_memory().await.unwrap();
        sqlx::query("INSERT INTO cameras (id, name) VALUES (1, 'Test')")
            .execute(&db.write)
            .await
            .unwrap();
        let insert = |kind: &'static str, exposure: Option<f64>, sub: i64, scalable: i64| {
            let db = db.clone();
            async move {
                sqlx::query(
                    "INSERT INTO masters
                        (master_type, path, content_hash, file_size, camera_id,
                         width_px, height_px, exposure_s, is_bias_subtracted, is_scalable)
                     VALUES (?, ?, ?, 1, 1, 10, 10, ?, ?, ?)",
                )
                .bind(kind)
                .bind(format!("{kind}{exposure:?}{sub}{scalable}.fits"))
                .bind(format!("{kind}{exposure:?}{sub}{scalable}"))
                .bind(exposure)
                .bind(sub)
                .bind(scalable)
                .execute(&db.write)
                .await
            }
        };
        insert("dark", Some(300.0), 1, 1).await.unwrap();
        insert("bias", None, 0, 0).await.unwrap();
        assert!(insert("flat", None, 0, 0).await.is_err(), "a master flat was kept");
        assert!(insert("dark", None, 0, 0).await.is_err(), "a dark with no exposure");
        assert!(insert("dark", Some(300.0), 0, 1).await.is_err(), "scaled with its bias in");
        assert!(insert("bias", None, 1, 1).await.is_err(), "a scalable bias");
    }

    /// Projects are kept by triggers, so no code path can forget one: a new
    /// frame, a frame moved to another target, and a frame restored from the
    /// trash after its project was deleted all end up with a project row.
    #[tokio::test]
    async fn every_identified_frame_has_a_project() {
        let db = Db::open_in_memory().await.unwrap();
        sqlx::query(
            "INSERT INTO cameras (id, name) VALUES (1, 'Test');
             INSERT INTO telescopes (id, name) VALUES (1, 'Scope');
             INSERT INTO optical_trains (id, name, telescope_id, camera_id, signature)
             VALUES (1, 'T', 1, 1, 'T1|C1');
             INSERT INTO targets (id, name, norm_name) VALUES (1, 'M 31', 'M31'), (2, 'M 33', 'M33');
             INSERT INTO frames
                (id, path, content_hash, file_size, camera_id, optical_train_id,
                 width_px, height_px, exposure_s, date_obs_utc, target_id)
             VALUES (1, 'a.fits', 'a', 1, 1, 1, 10, 10, 300, '2026-07-21T21:04:11Z', 1),
                    (2, 'b.fits', 'b', 1, 1, 1, 10, 10, 300, '2026-07-21T21:09:11Z', NULL);",
        )
        .execute(&db.write)
        .await
        .unwrap();

        let projects = || async {
            let rows: Vec<(i64, i64)> =
                sqlx::query_as("SELECT target_id, optical_train_id FROM projects ORDER BY 1")
                    .fetch_all(&db.read)
                    .await
                    .unwrap();
            rows
        };
        // An unidentified frame makes no project.
        assert_eq!(projects().await, vec![(1, 1)]);

        sqlx::query("UPDATE frames SET target_id = 2 WHERE id = 2")
            .execute(&db.write)
            .await
            .unwrap();
        assert_eq!(projects().await, vec![(1, 1), (2, 1)]);

        sqlx::query(
            "UPDATE frames SET deleted_at = '2026-07-22T00:00:00Z' WHERE id = 1;
             DELETE FROM projects WHERE target_id = 1;
             UPDATE frames SET deleted_at = NULL WHERE id = 1;",
        )
        .execute(&db.write)
        .await
        .unwrap();
        assert_eq!(projects().await, vec![(1, 1), (2, 1)]);

        let (name,): (String,) =
            sqlx::query_as("SELECT project_name FROM v_frames_full WHERE id = 1")
                .fetch_one(&db.read)
                .await
                .unwrap();
        assert_eq!(name, "M 31 · T");
    }

    #[tokio::test]
    async fn a_library_from_the_raw_frame_era_is_refused_in_words() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        {
            let options = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))
                .unwrap()
                .create_if_missing(true);
            let pool = SqlitePoolOptions::new().connect_with(options).await.unwrap();
            sqlx::query("CREATE TABLE calibration_groups (id INTEGER PRIMARY KEY)")
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
        }
        let err = Db::open(&path).await.err().expect("an old library opened");
        let text = format!("{err:#}");
        assert!(text.contains("earlier version"), "{text}");
        assert!(text.contains("Masters page"), "{text}");
    }

    #[tokio::test]
    async fn a_fresh_library_opens_twice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        let db = Db::open(&path).await.unwrap();
        db.write.close().await;
        db.read.close().await;
        Db::open(&path).await.unwrap();
    }

    #[tokio::test]
    async fn settings_round_trip_with_a_fallback() {
        let db = Db::open_in_memory().await.unwrap();
        assert_eq!(db.setting("dark_max_age_days", 99.0).await, 365.0);
        assert_eq!(db.setting("no_such_key", 42.0).await, 42.0);

        db.set_setting("dark_max_age_days", "180").await.unwrap();
        assert_eq!(db.setting("dark_max_age_days", 99.0).await, 180.0);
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
