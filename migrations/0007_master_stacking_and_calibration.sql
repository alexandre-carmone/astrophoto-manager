-- Building masters, and keeping what they calibrated.
--
-- Until now the library *matched* calibration frames to lights and stopped
-- there. `calibration_masters`, `master_source_frames` and the matcher's
-- preference for a master over a raw group have all existed since 0001, and
-- nothing has ever written a master row. This migration is what makes those
-- tables reachable, plus the one new tree they produce.
--
-- Three things arrive here.
--
--   1. `ingest_jobs` learns two new kinds. A stack or a calibrate run has
--      exactly the shape an import already has: queued, progress counters, a
--      cancellation token, an SSE stream, a restart sweep. A second job table
--      would duplicate the progress query, the events endpoint, the cancel
--      registry and the reconcile pass — four copies of machinery that is
--      already correct — so only the `kind` CHECK changes.
--
--   2. `calibration_masters` gains the provenance a *built* master needs, as
--      opposed to an imported one: the parameters it was stacked with, the job
--      that produced it, and the mosaic layout it preserved. The existing
--      columns already describe what a master *is*; these describe where it came
--      from, which is what makes a rebuild reproducible and a bad master
--      explicable.
--
--   3. `calibrated_frames` is a new tree, mirroring `frames` but derived. The
--      original FITS is never touched — that invariant is what makes
--      `content_hash` a stable identity for the file, the thumbnail and the path
--      — so a calibrated light is a *new* file with its own hash, pointing back
--      at the frame it came from and at every master that went into it.
--
-- ── Why the CHECK is edited rather than the table rebuilt ────────────────────
--
-- 0005 documents this at length and the reasoning is unchanged: relaxing a CHECK
-- would normally mean rebuilding the table, rebuilding means DROP TABLE, and
-- DROP TABLE fires the ON DELETE actions of everything referencing it. Here
-- `calibration_masters.stack_job_id` and `calibrated_frames.job_id` will
-- reference `ingest_jobs`, so a rebuild would silently unlink them. The schema
-- text is edited through `writable_schema` instead, which is SQLite's documented
-- mechanism for exactly the alterations ALTER TABLE cannot express.
--
-- The rules for that to be sound, from 0005: the new column list must match the
-- physical layout exactly and in order. So `params_json` is appended with a real
-- ALTER TABLE first, and the rewritten text lists it last.

-- ── 1. Two new job kinds ────────────────────────────────────────────────────

-- Both new kinds carry their form's parameters verbatim. Two reasons: a run is
-- reproducible from its own row, and re-opening a finished job in the UI shows
-- what was actually asked for rather than whatever the defaults are today.
ALTER TABLE ingest_jobs ADD COLUMN params_json TEXT;

PRAGMA writable_schema = ON;

-- Copied verbatim from 0005 with two edits: `kind` admits 'stack' and
-- 'calibrate', and `params_json` is appended.
UPDATE sqlite_master SET sql = 'CREATE TABLE ingest_jobs (
    id          INTEGER PRIMARY KEY,
    kind        TEXT NOT NULL CHECK (kind IN
                  (''scan'', ''upload'', ''stack'', ''calibrate'')),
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
    held        INTEGER NOT NULL DEFAULT 0,
    params_json TEXT
)'
WHERE type = 'table' AND name = 'ingest_jobs';

PRAGMA writable_schema = RESET;

-- ── 2. Built masters ────────────────────────────────────────────────────────

-- The exact request that produced this file. A master whose rejection settings
-- are unknown cannot be argued with.
ALTER TABLE calibration_masters ADD COLUMN stack_params_json TEXT;
ALTER TABLE calibration_masters ADD COLUMN stack_job_id INTEGER
    REFERENCES ingest_jobs(id) ON DELETE SET NULL;
-- Bumped when the stacking arithmetic changes, so masters built by an older
-- version are identifiable as stale rather than silently mixed with new ones.
ALTER TABLE calibration_masters ADD COLUMN stacker_version INTEGER;
ALTER TABLE calibration_masters ADD COLUMN bitpix INTEGER;
-- Carried through the stack unchanged. A master built from CFA frames is still
-- CFA, and calibrating with one that lost its pattern would subtract red from
-- green — a failure that produces a plausible-looking frame.
ALTER TABLE calibration_masters ADD COLUMN bayer_pattern TEXT
    CHECK (bayer_pattern IS NULL OR bayer_pattern IN ('RGGB', 'BGGR', 'GRBG', 'GBRG'));
ALTER TABLE calibration_masters ADD COLUMN row_order TEXT
    CHECK (row_order IS NULL OR row_order IN ('BOTTOM-UP', 'TOP-DOWN'));
ALTER TABLE calibration_masters ADD COLUMN rejected_sample_count INTEGER;
-- Masters get thumbnails like frames do; a master flat's dust motes are the
-- thing you most want to see without opening it.
ALTER TABLE calibration_masters ADD COLUMN thumb_state TEXT NOT NULL DEFAULT 'pending'
    CHECK (thumb_state IN ('pending', 'ok', 'failed', 'skipped'));

CREATE INDEX idx_masters_job ON calibration_masters (stack_job_id);

-- ── 3. Calibrated output ────────────────────────────────────────────────────

CREATE TABLE calibrated_frames (
    id              INTEGER PRIMARY KEY,
    source_frame_id INTEGER NOT NULL REFERENCES frames(id) ON DELETE CASCADE,
    path            TEXT NOT NULL UNIQUE,   -- relative to the library root
    content_hash    TEXT NOT NULL UNIQUE,
    file_size       INTEGER NOT NULL,
    width_px        INTEGER NOT NULL,
    height_px       INTEGER NOT NULL,
    bitpix          INTEGER NOT NULL,
    bayer_pattern   TEXT,
    row_order       TEXT,
    -- What was applied, so the file can be interpreted without re-deriving it.
    pedestal_adu    REAL NOT NULL DEFAULT 0,
    dark_scale      REAL,
    flat_norm_value REAL,
    background_median REAL,
    cosmetic_fixed  INTEGER NOT NULL DEFAULT 0,
    params_json     TEXT NOT NULL,
    job_id          INTEGER REFERENCES ingest_jobs(id) ON DELETE SET NULL,
    calibrator_version INTEGER NOT NULL,
    -- Recalibrating a light does not destroy what it replaced: the old row is
    -- marked superseded so anything already holding its id still resolves, and
    -- the file goes only when the user asks.
    is_superseded   INTEGER NOT NULL DEFAULT 0 CHECK (is_superseded IN (0, 1)),
    created_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

-- One live calibration per light. Superseded rows are deliberately outside the
-- constraint, so history can accumulate.
CREATE UNIQUE INDEX uq_calibrated_live ON calibrated_frames (source_frame_id)
    WHERE is_superseded = 0;
CREATE INDEX idx_calibrated_job    ON calibrated_frames (job_id);
CREATE INDEX idx_calibrated_source ON calibrated_frames (source_frame_id);

-- Which masters went in. ON DELETE RESTRICT rather than CASCADE: a master that a
-- file on disk depends on must be *retired*, not deleted, or the provenance of
-- something the user still holds becomes unanswerable.
CREATE TABLE calibrated_frame_masters (
    calibrated_id INTEGER NOT NULL REFERENCES calibrated_frames(id) ON DELETE CASCADE,
    role          TEXT NOT NULL CHECK (role IN ('bias', 'dark', 'flat', 'darkflat')),
    master_id     INTEGER NOT NULL REFERENCES calibration_masters(id) ON DELETE RESTRICT,
    PRIMARY KEY (calibrated_id, role)
) WITHOUT ROWID;

CREATE INDEX idx_calibrated_masters_master ON calibrated_frame_masters (master_id);

-- ── 4. Tunables ─────────────────────────────────────────────────────────────

INSERT INTO meta (key, value) VALUES
    ('stacker_version',          '1'),
    ('calibrator_version',       '1'),
    -- Peak working set for one stack job's strip buffers. 512 MiB keeps a
    -- 40-frame 26 MP stack comfortably inside a NAS-class machine, and the strip
    -- height is a memory knob only: the combined pixels are identical whatever
    -- it is set to.
    ('stack_memory_budget_mib',  '512'),
    -- Below this a master is worse than the raw set it replaces, because the
    -- matcher prefers a master and would then be choosing the worse option.
    ('stack_min_frames',         '5'),
    ('stack_default_rejection',  'winsorized_sigma'),
    ('stack_default_sigma_low',  '3.0'),
    ('stack_default_sigma_high', '3.0'),
    ('stack_default_iterations', '3'),
    ('calibrate_pedestal_adu',   '0'),
    ('cosmetic_hot_sigma',       '5.0'),
    ('cosmetic_cold_sigma',      '5.0'),
    ('flat_min_divisor',         '0.05');

UPDATE meta SET value = '4' WHERE key = 'schema_version';

-- ── Prove it ────────────────────────────────────────────────────────────────
--
-- The writable_schema edit above is only safe if the rewritten text still
-- matches the physical table. integrity_check is what makes that verifiable
-- rather than merely hoped for.

CREATE TEMP TABLE _schema_guard (ok TEXT NOT NULL CHECK (ok = 'ok'));
INSERT INTO _schema_guard SELECT * FROM pragma_integrity_check;
DROP TABLE _schema_guard;

CREATE TEMP TABLE _fk_guard (dangling INTEGER NOT NULL CHECK (dangling = 0));
INSERT INTO _fk_guard SELECT COUNT(*) FROM pragma_foreign_key_check;
DROP TABLE _fk_guard;
