-- Sessions become the unit you work in, and deletion becomes reversible.
--
-- Three things change shape here.
--
-- 1. A session is now created *first*, empty, and the frames you add to it fill
--    in what it is. That means `night_of` and `site_id` can no longer be NOT
--    NULL, and `UNIQUE (night_of, site_id)` has to go: one night can hold
--    several runs, and a session with no frames yet has no night at all. A
--    session is identified by its id and the moment it was created.
--
-- 2. Deleting a frame moves it to a trash that expires, rather than destroying
--    it. `deleted_at` is the whole mechanism: the row and the file both stay
--    where they are, and only a purge past the retention window is irreversible.
--
-- 3. An import can be aimed at a session, and frames that disagree with that
--    session about the night or the optical train are *held* rather than
--    committed, so the UI can ask before mixing them in.
--
-- ── Why the constraint changes are made in the schema, not by rebuilding ────
--
-- Relaxing NOT NULL and dropping a UNIQUE *table* constraint would normally mean
-- rebuilding the table, and rebuilding means `DROP TABLE sessions`. That is not
-- safe here. `DROP TABLE` performs an implicit DELETE which fires foreign key
-- actions, and `frames` and `calibration_groups` reference `sessions` with
-- ON DELETE SET NULL — the drop would silently unassign every frame in the
-- library. This was not theoretical: it is what the first version of this
-- migration did.
--
-- Every escape hatch is closed:
--
--   * `PRAGMA foreign_keys = OFF`, the documented fix, is a **no-op**. SQLite
--     ignores it inside a transaction, and sqlx-sqlite's migrator always wraps a
--     migration in one — it ignores the `-- no-transaction` marker entirely.
--   * `PRAGMA defer_foreign_keys` does work inside a transaction, but it defers
--     *violations*, not *actions*: the SET NULL still fires. Restoring the
--     references by hand afterwards then fails at COMMIT anyway, because the
--     implicit deletes bump a deferred-violation counter that a later re-insert
--     does not decrement — `foreign_key_check` comes back clean and the commit
--     still aborts.
--   * `PRAGMA legacy_alter_table` plus a rename fails for the same reason at the
--     point the old table is dropped.
--
-- So the table is never rebuilt. The only things changing are constraints, which
-- live in the schema text and not in the data, so the schema text is edited
-- directly through `writable_schema` — SQLite's documented mechanism for exactly
-- the alterations `ALTER TABLE` cannot express. No row is deleted, no action
-- fires, and every rowid stays where it was.
--
-- The rules for this to be sound: the new column list must match the physical
-- layout exactly, in order — so the two new columns are appended with real
-- `ALTER TABLE` statements first, and the rewritten text lists them last — and
-- the implicit index behind the dropped UNIQUE constraint has to be removed with
-- it, or SQLite is left enforcing a constraint that no longer exists in the
-- schema. `integrity_check` and `foreign_key_check` at the bottom are what make
-- the whole thing verifiable rather than merely hoped for.

-- ── Sessions ────────────────────────────────────────────────────────────────

ALTER TABLE sessions ADD COLUMN name TEXT;

-- Set only on sessions the ingest created for itself, to `night_of|site_id`.
-- The old UNIQUE (night_of, site_id) did two jobs at once: it stopped an
-- unattended scan from scattering one night across many sessions, and it forbade
-- you from ever having two. Only the first is worth keeping, so it moves to a
-- partial unique index over this column. Sessions you create by hand leave it
-- NULL and are unconstrained.
ALTER TABLE sessions ADD COLUMN auto_key TEXT;

-- Every session that exists today was created by the ingest resolver, so all of
-- them inherit an `auto_key` and keep merging exactly as they did before.
UPDATE sessions SET auto_key = night_of || '|' || site_id;

PRAGMA writable_schema = ON;

-- Identical to the original definition except that `night_of` and `site_id` lose
-- NOT NULL, `UNIQUE (night_of, site_id)` is gone, and the two appended columns
-- are declared. Column order matches the physical layout, which is what makes
-- this legal.
UPDATE sqlite_master SET sql = 'CREATE TABLE sessions (
    id                  INTEGER PRIMARY KEY,
    -- The local civil date of the evening the session began. Nullable now: an
    -- empty session has no date until frames arrive to supply one, or until you
    -- type it in yourself.
    night_of            TEXT,
    -- Also nullable, for the same reason.
    site_id             INTEGER REFERENCES sites(id) ON DELETE RESTRICT,
    bortle              INTEGER CHECK (bortle BETWEEN 1 AND 9),
    sqm                 REAL,
    moon_illumination   REAL CHECK (moon_illumination BETWEEN 0 AND 1),
    moon_altitude_deg   REAL,
    moon_separation_deg REAL,
    seeing_arcsec       REAL,
    transparency        INTEGER CHECK (transparency BETWEEN 1 AND 5),
    weather_notes       TEXT,
    notes               TEXT,
    started_at          TEXT,
    ended_at            TEXT,
    is_confirmed        INTEGER NOT NULL DEFAULT 0 CHECK (is_confirmed IN (0, 1)),
    created_at          TEXT NOT NULL DEFAULT (strftime(''%Y-%m-%dT%H:%M:%fZ'', ''now'')),
    -- Optional, and the only human-chosen part of a session''s identity.
    name                TEXT,
    auto_key            TEXT
)'
WHERE type = 'table' AND name = 'sessions';

-- The index SQLite built for UNIQUE (night_of, site_id). Leaving it behind would
-- keep enforcing a constraint the schema no longer declares.
DELETE FROM sqlite_master
WHERE type = 'index' AND name = 'sqlite_autoindex_sessions_1';

PRAGMA writable_schema = RESET;

-- Sessions are listed newest-first by when you made them, not by when you shot.
CREATE INDEX idx_sessions_created ON sessions (created_at DESC);
CREATE UNIQUE INDEX uq_sessions_auto ON sessions (auto_key) WHERE auto_key IS NOT NULL;

-- ── Trash ───────────────────────────────────────────────────────────────────

-- NULL means live. The file stays where it is while trashed, so restoring costs
-- nothing and only the purge ever touches the filesystem.
ALTER TABLE frames ADD COLUMN deleted_at TEXT;

CREATE INDEX idx_frames_deleted ON frames (deleted_at) WHERE deleted_at IS NOT NULL;

-- `content_hash` and `path` stay UNIQUE across trashed rows on purpose:
-- re-importing a file whose frame is in the trash then lands on the existing
-- duplicate branch, which restores it instead of refusing it.

INSERT INTO meta (key, value) VALUES ('trash_retention_days', '30');

-- ── Import jobs: aim at a session, hold what disagrees ──────────────────────

ALTER TABLE ingest_jobs ADD COLUMN override_session INTEGER
    REFERENCES sessions(id) ON DELETE SET NULL;
-- When 0, a frame whose night or train disagrees with the target session is
-- held for confirmation instead of committed.
ALTER TABLE ingest_jobs ADD COLUMN confirm_mismatch INTEGER NOT NULL DEFAULT 0
    CHECK (confirm_mismatch IN (0, 1));
ALTER TABLE ingest_jobs ADD COLUMN held INTEGER NOT NULL DEFAULT 0;

PRAGMA writable_schema = ON;

-- Only the `state` CHECK changes: a job that held frames back is not done, it is
-- paused mid-question, and calling that 'done' would be a lie the UI has to work
-- around.
UPDATE sqlite_master SET sql = 'CREATE TABLE ingest_jobs (
    id          INTEGER PRIMARY KEY,
    kind        TEXT NOT NULL CHECK (kind IN (''scan'', ''upload'')),
    root_path   TEXT,
    delete_source INTEGER NOT NULL DEFAULT 0 CHECK (delete_source IN (0, 1)),
    state       TEXT NOT NULL CHECK (state IN
                  (''queued'', ''discovering'', ''running'', ''needs_confirmation'',
                   ''done'', ''failed'', ''cancelled'')),
    total       INTEGER NOT NULL DEFAULT 0,
    processed   INTEGER NOT NULL DEFAULT 0,
    imported    INTEGER NOT NULL DEFAULT 0,
    duplicates  INTEGER NOT NULL DEFAULT 0,
    skipped     INTEGER NOT NULL DEFAULT 0,
    failed      INTEGER NOT NULL DEFAULT 0,
    error       TEXT,
    created_at  TEXT NOT NULL DEFAULT (strftime(''%Y-%m-%dT%H:%M:%fZ'', ''now'')),
    started_at  TEXT,
    finished_at TEXT,
    override_target   TEXT,
    override_night_of TEXT,
    override_mosaic   INTEGER NOT NULL DEFAULT 0 CHECK (override_mosaic IN (0, 1)),
    override_panel    INTEGER,
    override_session  INTEGER REFERENCES sessions(id) ON DELETE SET NULL,
    confirm_mismatch  INTEGER NOT NULL DEFAULT 0 CHECK (confirm_mismatch IN (0, 1)),
    held        INTEGER NOT NULL DEFAULT 0
)'
WHERE type = 'table' AND name = 'ingest_jobs';

-- Likewise: only the `state` CHECK changes, to admit 'held'. For a held upload
-- `source_path` points at the retained staging copy, so confirming never asks
-- the browser to send the bytes again.
UPDATE sqlite_master SET sql = 'CREATE TABLE ingest_items (
    id           INTEGER PRIMARY KEY,
    job_id       INTEGER NOT NULL REFERENCES ingest_jobs(id) ON DELETE CASCADE,
    source_path  TEXT NOT NULL,
    content_hash TEXT,
    state        TEXT NOT NULL CHECK (state IN
                   (''discovered'', ''hashing'', ''duplicate'', ''parsing'', ''resolved'',
                    ''staged'', ''committed'', ''held'', ''failed'', ''skipped'')),
    frame_id     INTEGER REFERENCES frames(id) ON DELETE SET NULL,
    stage_failed TEXT,
    error        TEXT,
    attempts     INTEGER NOT NULL DEFAULT 0,
    updated_at   TEXT NOT NULL DEFAULT (strftime(''%Y-%m-%dT%H:%M:%fZ'', ''now''))
)'
WHERE type = 'table' AND name = 'ingest_items';

PRAGMA writable_schema = RESET;

-- ── Views must not show what is in the trash ────────────────────────────────

DROP VIEW v_frames_full;
CREATE VIEW v_frames_full AS
SELECT
    f.*,
    t.name  AS target_name,
    p.panel_index,
    p.label AS panel_label,
    fi.name AS filter_name,
    fi.kind AS filter_kind,
    c.name  AS camera_name,
    c.is_cooled,
    c.full_well_adu,
    ot.name AS train_name,
    s.night_of,
    s.name  AS session_name,
    s.created_at AS session_created_at,
    si.name AS site_name,
    COALESCE(s.bortle, si.bortle) AS effective_bortle,
    q.hfr_px,
    q.fwhm_arcsec,
    q.star_count,
    q.eccentricity,
    q.background_median
FROM frames f
JOIN      cameras        c  ON c.id  = f.camera_id
LEFT JOIN targets        t  ON t.id  = f.target_id
LEFT JOIN mosaic_panels  p  ON p.id  = f.panel_id
LEFT JOIN filters        fi ON fi.id = f.filter_id
LEFT JOIN optical_trains ot ON ot.id = f.optical_train_id
LEFT JOIN sessions       s  ON s.id  = f.session_id
LEFT JOIN sites          si ON si.id = s.site_id
LEFT JOIN frame_quality  q  ON q.frame_id = f.id
WHERE f.deleted_at IS NULL;

DROP VIEW v_integration_summary;
CREATE VIEW v_integration_summary AS
SELECT
    f.target_id,
    t.name AS target_name,
    f.panel_id,
    p.panel_index,
    f.filter_id,
    fi.name AS filter_name,
    f.optical_train_id,
    ot.name AS train_name,
    COUNT(*)                                    AS frame_count,
    SUM(f.exposure_s)                           AS total_exposure_s,
    SUM(CASE WHEN f.is_rejected = 1 THEN 1 ELSE 0 END) AS rejected_count,
    SUM(CASE WHEN f.is_rejected = 0 THEN f.exposure_s ELSE 0 END) AS kept_exposure_s,
    MIN(f.date_obs_utc)                         AS first_obs_utc,
    MAX(f.date_obs_utc)                         AS last_obs_utc,
    COUNT(DISTINCT f.session_id)                AS session_count
FROM frames f
LEFT JOIN targets        t  ON t.id  = f.target_id
LEFT JOIN mosaic_panels  p  ON p.id  = f.panel_id
LEFT JOIN filters        fi ON fi.id = f.filter_id
LEFT JOIN optical_trains ot ON ot.id = f.optical_train_id
WHERE f.frame_type = 'light' AND f.deleted_at IS NULL
GROUP BY f.target_id, f.panel_id, f.filter_id, f.optical_train_id;

UPDATE meta SET value = '2' WHERE key = 'schema_version';

-- ── Prove it ────────────────────────────────────────────────────────────────
--
-- Editing the schema by hand earns a proof that the result is still coherent.
-- A bare `PRAGMA integrity_check` only *returns* its verdict, which a batch
-- execute would discard in silence; funnelling both checks through a CHECK
-- constraint turns a bad result into an abort, and an aborted migration rolls
-- back whole.

CREATE TEMP TABLE _schema_guard (ok TEXT NOT NULL CHECK (ok = 'ok'));
INSERT INTO _schema_guard SELECT * FROM pragma_integrity_check;
DROP TABLE _schema_guard;

CREATE TEMP TABLE _fk_guard (dangling INTEGER NOT NULL CHECK (dangling = 0));
INSERT INTO _fk_guard SELECT COUNT(*) FROM pragma_foreign_key_check;
DROP TABLE _fk_guard;
