-- Plate solving, an offline deep-sky catalogue, and field suggestions.
--
-- The problem: a light frame's target comes almost entirely from the OBJECT
-- header card, which is the least trustworthy field in a FITS header. When it
-- is useless the frame simply lands unclassified, even when the header carries
-- a perfectly good plate solve saying exactly where the telescope pointed.
--
-- Three additions, in dependency order:
--
--   1. frames gains solve_state, mirroring thumb_state/stats_state, so the
--      deferred queue that already computes thumbnails can carry plate solving
--      too — no new worker, no new backpressure to reason about.
--
--   2. dso_catalog is a *reference* table, deliberately separate from targets.
--      targets is the list of objects you are imaging; the catalogue is the
--      list of objects that exist. Merging them would make /api/targets return
--      fifteen thousand rows, and it would break find_target_by_position, which
--      is only meaningful because it insists on exactly one hit in the cone.
--
--   3. frame_target_suggestions records a *guess*, never a decision.
--      frames.target_id stays NULL until a human accepts one. Recognising a
--      field by position is good enough to offer and not good enough to assert.

-- ── 1. Plate solving state ──────────────────────────────────────────────────

-- 'pending'  waiting for the solver
-- 'ok'       a reliable WCS exists, from the header or from the solver
-- 'failed'   the solver ran and found nothing
-- 'skipped'  not a light, solving disabled, no solver installed, or no seed
ALTER TABLE frames ADD COLUMN solve_state TEXT NOT NULL DEFAULT 'pending'
    CHECK (solve_state IN ('pending', 'ok', 'failed', 'skipped'));

-- Who produced the WCS. coord_source stays 'wcs' for a solver result: it
-- records how much the coordinates can be *trusted*, and a solve is a solve
-- whoever ran it. Widening its CHECK would mean rebuilding frames, which 0005
-- explains at length is not something to do casually.
ALTER TABLE frames ADD COLUMN solver TEXT;      -- NULL | 'header' | 'astap'
ALTER TABLE frames ADD COLUMN solved_at TEXT;

-- Everything already imported has whatever its header gave it and has never
-- been near a solver. Lights that already carry a WCS are done; the rest are
-- candidates. Calibration frames are never solved — there is nothing to solve.
UPDATE frames SET solve_state = 'ok', solver = 'header'
    WHERE frame_type = 'light' AND coord_source = 'wcs';
UPDATE frames SET solve_state = 'skipped' WHERE frame_type <> 'light';

CREATE INDEX idx_frames_solve_state ON frames (solve_state)
    WHERE solve_state = 'pending';

-- ── 2. The bundled catalogue ────────────────────────────────────────────────

CREATE TABLE dso_catalog (
    id                INTEGER PRIMARY KEY,
    designation       TEXT NOT NULL,          -- display form: 'M 31', 'Sh2-155'
    norm_key          TEXT NOT NULL UNIQUE,   -- resolve::normalize_key form: 'M31'
    catalog           TEXT NOT NULL,          -- 'M', 'NGC', 'IC', 'SH2', 'LDN', 'B', ...
    catalog_number    TEXT NOT NULL,
    common_name       TEXT,                   -- 'Andromeda Galaxy'
    object_type       TEXT NOT NULL,          -- 'G', 'GC', 'OC', 'PN', 'HII', 'DN', 'SNR'
    ra_j2000_deg      REAL NOT NULL,
    dec_j2000_deg     REAL NOT NULL,
    size_major_arcmin REAL,
    size_minor_arcmin REAL,
    magnitude         REAL,
    -- Prominence, 0..100. A field containing both M 31 and a 14th-magnitude
    -- anonymous NGC galaxy is a picture of M 31; geometry alone cannot tell you
    -- that, because both are equally *in* the frame.
    rank              INTEGER NOT NULL DEFAULT 50
);

-- Same shape as idx_targets_radec, and used the same way: a declination range
-- the index can serve, then exact angular separation on the survivors.
CREATE INDEX idx_dso_radec ON dso_catalog (dec_j2000_deg, ra_j2000_deg);
CREATE INDEX idx_dso_catalog ON dso_catalog (catalog, catalog_number);

-- Cross identifications and common names, normalized: 'NGC224' -> M 31,
-- 'ANDROMEDAGALAXY' -> M 31. This is what lets the rename box accept what
-- people actually type.
CREATE TABLE dso_alias (
    alias      TEXT PRIMARY KEY,              -- normalize_key form
    catalog_id INTEGER NOT NULL REFERENCES dso_catalog(id) ON DELETE CASCADE
);

CREATE INDEX idx_dso_alias_object ON dso_alias (catalog_id);

-- ── 3. Suggestions ──────────────────────────────────────────────────────────

-- One live suggestion per frame, not many. The runners-up a user might want
-- instead live in the alternatives JSON, which is what the rename dropdown
-- reads; separate rows for them would buy nothing and would turn "is this frame
-- still unidentified" from a column read into a GROUP BY.
CREATE TABLE frame_target_suggestions (
    frame_id        INTEGER PRIMARY KEY REFERENCES frames(id) ON DELETE CASCADE,
    -- Exactly one of these two is the subject. A target_id suggestion means
    -- "this looks like something you are already imaging", which outranks a
    -- catalogue hit because accepting it needs no new row at all.
    catalog_id      INTEGER REFERENCES dso_catalog(id) ON DELETE CASCADE,
    target_id       INTEGER REFERENCES targets(id)     ON DELETE CASCADE,
    source          TEXT NOT NULL CHECK (source IN ('catalog', 'target', 'header')),
    separation_deg  REAL,
    score           REAL NOT NULL DEFAULT 0,
    -- JSON array of {catalog_id, designation, common_name, separation_deg, score}
    alternatives    TEXT NOT NULL DEFAULT '[]',
    -- 'rejected' is sticky: a rescan must never resurrect a guess the user has
    -- already turned down.
    state           TEXT NOT NULL DEFAULT 'open'
                      CHECK (state IN ('open', 'accepted', 'rejected')),
    catalog_version INTEGER NOT NULL DEFAULT 0,
    created_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    decided_at      TEXT,
    -- An open suggestion has to be *of* something. A rejection does not: "I
    -- looked at this field and do not want to be asked about it again" is a
    -- decision worth recording even when nothing was ever proposed, and it is
    -- what stops a rescan re-offering a guess for a field the user has already
    -- dismissed.
    CHECK (state = 'rejected' OR catalog_id IS NOT NULL OR target_id IS NOT NULL)
);

CREATE INDEX idx_suggestions_state ON frame_target_suggestions (state)
    WHERE state = 'open';

-- ── 4. Tunables, alongside the calibration thresholds ───────────────────────

INSERT INTO meta (key, value) VALUES
    -- Bumped by the server when it seeds a newer compiled-in catalogue.
    -- 0 forces the first seed to run.
    ('dso_catalog_version',      '0'),
    -- Below this a candidate is not worth showing at all.
    ('identify_min_score',       '0.25'),
    -- How much better the best candidate must be than the runner-up before it
    -- is offered as *the* answer rather than as one of several.
    ('identify_ambiguity_ratio', '1.25'),
    -- Field size assumed when neither a solve nor a focal length gives one.
    ('identify_default_fov_deg', '1.0');

-- ── 5. The frame view carries its suggestion ────────────────────────────────
--
-- Recreated wholesale rather than patched: SQLite has no ALTER VIEW, and the
-- detail panel wants the suggestion inline rather than as a second request per
-- frame. Body copied from 0005, which last rewrote it to hide trashed frames.
-- f.* picks up the three new frame columns with no change to row_to_json.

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
    q.background_median,
    sug.state          AS suggestion_state,
    sug.source         AS suggestion_source,
    sug.score          AS suggestion_score,
    sug.separation_deg AS suggestion_separation_deg,
    sug.alternatives   AS suggestion_alternatives,
    sug.target_id      AS suggestion_target_id,
    d.id               AS suggestion_catalog_id,
    d.designation      AS suggestion_designation,
    d.common_name      AS suggestion_common_name,
    d.object_type      AS suggestion_object_type
FROM frames f
JOIN      cameras        c  ON c.id  = f.camera_id
LEFT JOIN targets        t  ON t.id  = f.target_id
LEFT JOIN mosaic_panels  p  ON p.id  = f.panel_id
LEFT JOIN filters        fi ON fi.id = f.filter_id
LEFT JOIN optical_trains ot ON ot.id = f.optical_train_id
LEFT JOIN sessions       s  ON s.id  = f.session_id
LEFT JOIN sites          si ON si.id = s.site_id
LEFT JOIN frame_quality  q  ON q.frame_id = f.id
LEFT JOIN frame_target_suggestions sug ON sug.frame_id = f.id AND sug.state = 'open'
LEFT JOIN dso_catalog    d  ON d.id  = sug.catalog_id
WHERE f.deleted_at IS NULL;

UPDATE meta SET value = '3' WHERE key = 'schema_version';

-- ── Prove it ────────────────────────────────────────────────────────────────

CREATE TEMP TABLE _fk_guard (dangling INTEGER NOT NULL CHECK (dangling = 0));
INSERT INTO _fk_guard SELECT COUNT(*) FROM pragma_foreign_key_check;
DROP TABLE _fk_guard;
