-- Astrophoto Manager — schema.
--
-- The library archives *calibrated* light frames, and keeps a shared library of
-- master bias and master dark frames beside them. Nothing is calibrated here:
-- Siril, PixInsight or N.I.N.A. do that before the files arrive. What the
-- library adds is what a folder of FITS cannot: where each frame belongs (night,
-- target, optical train, filter, mosaic panel), how good it is, how much
-- integration a project has, and which master in the library fits the next
-- night's lights.
--
-- Raw frames are not kept — not raw lights, not raw bias, darks or flats — and
-- neither are master flats, which only fit the night they were shot.
--
-- Conventions used throughout:
--   * Timestamps are TEXT, ISO-8601, UTC, millisecond precision. They sort
--     lexicographically, which is all SQLite needs, and they stay readable when
--     poking at the database with the sqlite3 CLI — which you will do often.
--     Dates without a time are 'YYYY-MM-DD'.
--   * Booleans are INTEGER with a CHECK, because SQLite has no boolean type and
--     an unchecked INTEGER eventually holds a 2.
--   * Every id is INTEGER PRIMARY KEY, i.e. a rowid alias.
--   * File paths are stored RELATIVE to the library root. This is what makes the
--     whole library relocatable: moving it to a different NAS mount is a config
--     change, not a database migration.
--
-- This file replaced eleven migrations when the library stopped archiving raw
-- frames. A database created by those is refused at startup (see `db.rs`)
-- rather than migrated: its raw frames have no place in this schema.

-- ── Meta / settings ─────────────────────────────────────────────────────────
--
-- One key/value table rather than a settings table per domain: there are about
-- a dozen knobs total, and typed accessors in Rust give back the type safety.

CREATE TABLE meta (
    key        TEXT PRIMARY KEY,
    value      TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

INSERT INTO meta (key, value) VALUES
    -- Marks a library created by this schema, for the legacy check in db.rs.
    ('library_format',               '2'),
    ('thumb_version',                '1'),
    -- Master-matching thresholds; see astro-core::calibration::MatchConfig for
    -- what each one means and why it defaults where it does.
    ('dark_temp_tolerance_c',        '1.0'),
    ('dark_temp_tolerance_derived_c','2.0'),
    ('uncooled_temp_tolerance_c',    '3.0'),
    ('dark_max_age_days',            '365'),
    ('dark_exposure_tolerance',      '0.02'),
    ('dark_scale_min_ratio',         '0.25'),
    ('dark_scale_max_ratio',         '4.0'),
    -- Fraction of the frame's field of view within which two pointings are
    -- considered the same mosaic panel. 0.30 sits comfortably above any dither
    -- (tens of pixels) and below any sane mosaic step (panels overlap 10-20%,
    -- so their centres are at least 0.8 x FOV apart).
    ('mosaic_panel_fov_fraction',    '0.30'),
    -- How long a trashed frame waits before the hourly purge deletes it.
    ('trash_retention_days',         '30'),
    -- Site used when a header carries no coordinates; the sentinel below.
    ('default_site_id',              '1'),
    -- Bumped by the server when it seeds a newer compiled-in catalogue.
    -- 0 forces the first seed to run.
    ('dso_catalog_version',          '0'),
    -- Below this a field identification is not worth showing at all.
    ('identify_min_score',           '0.25'),
    -- Field size assumed when neither a solve nor a focal length gives one.
    ('identify_default_fov_deg',     '1.0');

-- ── Sites and sessions ──────────────────────────────────────────────────────

CREATE TABLE sites (
    id            INTEGER PRIMARY KEY,
    name          TEXT NOT NULL UNIQUE,
    latitude_deg  REAL,
    longitude_deg REAL,
    elevation_m   REAL,
    timezone      TEXT,                                   -- IANA, e.g. 'Europe/Paris'
    bortle        INTEGER CHECK (bortle BETWEEN 1 AND 9),
    sqm           REAL,
    notes         TEXT,
    created_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

-- A sentinel row for frames whose headers carry no site coordinates.
INSERT INTO sites (id, name, timezone, notes)
VALUES (1, 'Unknown site', 'UTC', 'Fallback for frames whose headers carry no site coordinates.');

-- A session is one night's imaging, and the unit you import into. It is created
-- *first*, empty, and the frames you add fill in what it is — so `night_of` and
-- `site_id` are nullable, and one night can hold several sessions. Its directory
-- on disk is named by id alone: renaming a session or correcting its night is an
-- UPDATE, never a walk over its files.
CREATE TABLE sessions (
    id                  INTEGER PRIMARY KEY,
    -- The local civil date of the *evening* the session began, computed as the
    -- local date of (observation time - 12h), so a night that crosses midnight
    -- stays one session. NULL until frames supply one or you type it in.
    night_of            TEXT,
    site_id             INTEGER REFERENCES sites(id) ON DELETE RESTRICT,
    -- Sky quality genuinely varies night to night (haze, moon), so Bortle lives
    -- on the site as a baseline and is overridable per session.
    bortle              INTEGER CHECK (bortle BETWEEN 1 AND 9),
    sqm                 REAL,
    moon_illumination   REAL CHECK (moon_illumination BETWEEN 0 AND 1),
    moon_altitude_deg   REAL,
    moon_separation_deg REAL,
    seeing_arcsec       REAL,
    transparency        INTEGER CHECK (transparency BETWEEN 1 AND 5),
    weather_notes       TEXT,
    notes               TEXT,
    started_at          TEXT,                             -- min(date_obs), maintained on ingest
    ended_at            TEXT,                             -- max(date_obs), maintained on ingest
    is_confirmed        INTEGER NOT NULL DEFAULT 0 CHECK (is_confirmed IN (0, 1)),
    created_at          TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    -- Optional, and the only human-chosen part of a session's identity.
    name                TEXT,
    -- Set only on sessions the ingest created for itself, to `night_of|site_id`,
    -- so an unattended scan cannot scatter one night across many sessions.
    -- Sessions you create by hand leave it NULL and are unconstrained.
    auto_key            TEXT
);

CREATE INDEX idx_sessions_night   ON sessions (night_of DESC);
-- Sessions are listed newest-first by when you made them, not by when you shot.
CREATE INDEX idx_sessions_created ON sessions (created_at DESC);
CREATE UNIQUE INDEX uq_sessions_auto ON sessions (auto_key) WHERE auto_key IS NOT NULL;

-- ── Targets and mosaic panels ───────────────────────────────────────────────

CREATE TABLE targets (
    id             INTEGER PRIMARY KEY,
    name           TEXT NOT NULL,           -- display form, e.g. 'M 31 — Andromeda Galaxy'
    norm_name      TEXT NOT NULL UNIQUE,    -- match key, e.g. 'M31'
    catalog        TEXT,                    -- 'M', 'NGC', 'IC', 'SH2', 'LDN', ...
    catalog_number TEXT,
    object_type    TEXT,
    ra_j2000_deg   REAL,
    dec_j2000_deg  REAL,
    -- Denormalized from COUNT(panels) > 1 purely so the library grid can filter
    -- on it without a correlated subquery.
    is_mosaic      INTEGER NOT NULL DEFAULT 0 CHECK (is_mosaic IN (0, 1)),
    notes          TEXT,
    created_at     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE INDEX idx_targets_radec ON targets (dec_j2000_deg, ra_j2000_deg);

CREATE TABLE target_aliases (
    alias     TEXT PRIMARY KEY,             -- normalized
    target_id INTEGER NOT NULL REFERENCES targets(id) ON DELETE CASCADE,
    source    TEXT NOT NULL DEFAULT 'user' CHECK (source IN ('user', 'catalog', 'header'))
);

CREATE INDEX idx_target_aliases_target ON target_aliases (target_id);

-- Every light belongs to a panel, always: a non-mosaic target simply gets one
-- auto panel at index 0. This removes every "if mosaic then ... else ..." branch
-- from the queries and the UI, and it turns "this target turned out to be a
-- 2-panel mosaic" into a plain INSERT rather than a reshaping of existing rows.
CREATE TABLE mosaic_panels (
    id            INTEGER PRIMARY KEY,
    target_id     INTEGER NOT NULL REFERENCES targets(id) ON DELETE CASCADE,
    panel_index   INTEGER NOT NULL,         -- 0-based; 0 is the sole panel of a simple target
    label         TEXT,                     -- 'A1', 'Panel 3'
    ra_j2000_deg  REAL,
    dec_j2000_deg REAL,
    rotation_deg  REAL,
    radius_deg    REAL,                     -- acceptance radius, derived from the FOV
    is_auto       INTEGER NOT NULL DEFAULT 1 CHECK (is_auto IN (0, 1)),
    created_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (target_id, panel_index)
);

CREATE INDEX idx_panels_target ON mosaic_panels (target_id);

-- ── Equipment ───────────────────────────────────────────────────────────────

CREATE TABLE telescopes (
    id              INTEGER PRIMARY KEY,
    name            TEXT NOT NULL UNIQUE,
    vendor          TEXT,
    model           TEXT,
    aperture_mm     REAL,
    focal_length_mm REAL,
    kind            TEXT NOT NULL DEFAULT 'imaging' CHECK (kind IN ('imaging', 'guide')),
    notes           TEXT,
    created_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE cameras (
    id                INTEGER PRIMARY KEY,
    name              TEXT NOT NULL UNIQUE,
    vendor            TEXT,
    model             TEXT,
    sensor            TEXT,
    pixel_size_um_x   REAL,
    pixel_size_um_y   REAL,
    sensor_width_px   INTEGER,
    sensor_height_px  INTEGER,
    bit_depth         INTEGER,
    full_well_adu     REAL,
    is_color          INTEGER NOT NULL DEFAULT 0 CHECK (is_color IN (0, 1)),
    bayer_pattern     TEXT CHECK (bayer_pattern IN ('RGGB', 'BGGR', 'GRBG', 'GBRG')),
    -- Decides how a master dark is compared with the lights. A cooled camera
    -- holds a commanded setpoint, so its darks are matched on SET-TEMP under an
    -- age limit; an uncooled one tracks ambient, so only the measured CCD-TEMP
    -- means anything.
    -- Auto-detected on import but always flagged for confirmation, because
    -- guessing it wrong silently corrupts every dark match.
    is_cooled         INTEGER NOT NULL DEFAULT 0 CHECK (is_cooled IN (0, 1)),
    has_amp_glow      INTEGER NOT NULL DEFAULT 0 CHECK (has_amp_glow IN (0, 1)),
    dark_max_age_days INTEGER,              -- NULL falls back to the global default
    role              TEXT NOT NULL DEFAULT 'imaging' CHECK (role IN ('imaging', 'guide')),
    is_confirmed      INTEGER NOT NULL DEFAULT 0 CHECK (is_confirmed IN (0, 1)),
    notes             TEXT,
    created_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE camera_aliases (
    alias     TEXT PRIMARY KEY,             -- normalized INSTRUME string
    camera_id INTEGER NOT NULL REFERENCES cameras(id) ON DELETE CASCADE
);

CREATE TABLE mounts (
    id         INTEGER PRIMARY KEY,
    name       TEXT NOT NULL UNIQUE,
    vendor     TEXT,
    model      TEXT,
    payload_kg REAL,
    is_goto    INTEGER NOT NULL DEFAULT 1 CHECK (is_goto IN (0, 1)),
    notes      TEXT,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE filter_wheels (
    id         INTEGER PRIMARY KEY,
    name       TEXT NOT NULL UNIQUE,
    vendor     TEXT,
    model      TEXT,
    slot_count INTEGER,
    notes      TEXT,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

-- Filters are modelled globally rather than per-wheel, because a physical filter
-- can move between rigs.
CREATE TABLE filters (
    id           INTEGER PRIMARY KEY,
    name         TEXT NOT NULL,             -- display, e.g. 'Ha 3nm'
    norm_name    TEXT NOT NULL UNIQUE,      -- match key, e.g. 'HA'
    kind         TEXT CHECK (kind IN
                   ('L','R','G','B','Ha','OIII','SII','Hb','UVIR','Dual','Tri','Clear','None','Other')),
    bandwidth_nm REAL,
    center_nm    REAL,
    vendor       TEXT,
    created_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

-- The sentinel filter for one-shot-colour and filterless rigs.
--
-- This exists so filter_id is NEVER NULL on lights. Integration is grouped by
-- filter, and in SQL `NULL = NULL` is NULL, not true — a nullable filter would
-- split an OSC rig's frames into groups that never add up.
INSERT INTO filters (id, name, norm_name, kind)
VALUES (1, 'None', 'NONE', 'None');

CREATE TABLE filter_aliases (
    alias     TEXT PRIMARY KEY,             -- normalized header string
    filter_id INTEGER NOT NULL REFERENCES filters(id) ON DELETE CASCADE
);

CREATE TABLE correctors (
    id         INTEGER PRIMARY KEY,
    name       TEXT NOT NULL UNIQUE,
    kind       TEXT NOT NULL CHECK (kind IN
                 ('reducer', 'flattener', 'reducer-flattener', 'barlow', 'none')),
    factor     REAL,
    vendor     TEXT,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

-- The optical train is half of a project's identity (see `projects`): the same
-- object shot through a different scope, or the same scope with a different
-- camera, is a different data set that does not integrate with the first.
CREATE TABLE optical_trains (
    id                        INTEGER PRIMARY KEY,
    name                      TEXT NOT NULL UNIQUE,
    telescope_id              INTEGER NOT NULL REFERENCES telescopes(id) ON DELETE RESTRICT,
    camera_id                 INTEGER NOT NULL REFERENCES cameras(id)    ON DELETE RESTRICT,
    corrector_id              INTEGER REFERENCES correctors(id),
    filter_wheel_id           INTEGER REFERENCES filter_wheels(id),
    mount_id                  INTEGER REFERENCES mounts(id),
    guide_telescope_id        INTEGER REFERENCES telescopes(id),
    guide_camera_id           INTEGER REFERENCES cameras(id),
    effective_focal_length_mm REAL,
    signature                 TEXT NOT NULL UNIQUE,  -- 'T3|C1|R2|W1|M1' from the ids above
    -- Always 0 on auto-creation. A spuriously duplicated train silently splits
    -- every project shot through the original, so first sight demands
    -- confirmation.
    is_confirmed              INTEGER NOT NULL DEFAULT 0 CHECK (is_confirmed IN (0, 1)),
    created_at                TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    retired_at                TEXT
);

CREATE INDEX idx_trains_camera ON optical_trains (camera_id);


-- ── Frames ──────────────────────────────────────────────────────────────────
--
-- One row per calibrated light. Every frame here was calibrated before it was
-- imported; the columns describe how it was shot (read from the header the
-- calibrating tool carried over) and where it belongs.

CREATE TABLE frames (
    id         INTEGER PRIMARY KEY,

    -- Storage identity ------------------------------------------------------
    content_hash  TEXT NOT NULL UNIQUE,     -- BLAKE3-256 hex of the whole file
    path          TEXT NOT NULL UNIQUE,     -- relative to the library root
    original_path TEXT,                     -- where it came from, for provenance
    file_size     INTEGER NOT NULL,
    file_mtime    TEXT,
    -- 0 between the commit of this row and the file landing at `path`. A startup
    -- janitor reconciles anything left at 0. See the ordering note in ingest.
    materialized  INTEGER NOT NULL DEFAULT 0 CHECK (materialized IN (0, 1)),
    imported_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    -- NULL means live. The file stays where it is while trashed, so restoring
    -- costs nothing and only the purge ever touches the filesystem.
    -- `content_hash` and `path` stay UNIQUE across trashed rows on purpose:
    -- re-importing a trashed file restores it instead of refusing it.
    deleted_at    TEXT,

    -- Resolved context ------------------------------------------------------
    session_id       INTEGER REFERENCES sessions(id)       ON DELETE SET NULL,
    optical_train_id INTEGER NOT NULL REFERENCES optical_trains(id) ON DELETE RESTRICT,
    camera_id        INTEGER NOT NULL REFERENCES cameras(id) ON DELETE RESTRICT,
    -- NULL until the frame is identified: OBJECT was blank or a sequence name,
    -- and a field suggestion has not been accepted yet.
    target_id        INTEGER REFERENCES targets(id)        ON DELETE SET NULL,
    panel_id         INTEGER REFERENCES mosaic_panels(id)  ON DELETE SET NULL,
    filter_id        INTEGER NOT NULL DEFAULT 1 REFERENCES filters(id),

    -- Acquisition parameters ------------------------------------------------
    date_obs_utc TEXT NOT NULL,             -- exposure START, UTC
    exposure_s   REAL NOT NULL,
    gain         INTEGER,
    offset_adu   INTEGER,
    readout_mode TEXT,
    bin_x        INTEGER NOT NULL DEFAULT 1,
    bin_y        INTEGER NOT NULL DEFAULT 1,
    width_px     INTEGER NOT NULL,
    height_px    INTEGER NOT NULL,
    bitpix       INTEGER,
    -- 3 for a light debayered during calibration, 1 for mono or CFA.
    color_planes INTEGER NOT NULL DEFAULT 1 CHECK (color_planes IN (1, 3)),
    set_temp_c   REAL,
    ccd_temp_c   REAL,
    temp_source  TEXT NOT NULL DEFAULT 'none' CHECK (temp_source IN ('set', 'ccd', 'user', 'none')),

    -- Cropped readout origin. Without it a subframe cannot be matched against a
    -- full-frame master, because we would not know where to crop.
    roi_x        INTEGER,
    roi_y        INTEGER,

    -- Pointing and geometry -------------------------------------------------
    ra_j2000_deg     REAL,
    dec_j2000_deg    REAL,
    -- How much the coordinates can be trusted. Stays 'wcs' for a solver result:
    -- a solve is a solve whoever ran it, and `solver` records who.
    coord_source     TEXT NOT NULL DEFAULT 'none'
                       CHECK (coord_source IN ('wcs', 'radec', 'objct', 'user', 'none')),
    rotation_deg     REAL,
    pixel_scale_asec REAL,
    fov_w_deg        REAL,
    fov_h_deg        REAL,
    airmass          REAL,
    altitude_deg     REAL,
    azimuth_deg      REAL,
    -- 'pending' waiting for the solver; 'ok' a reliable WCS exists, from the
    -- header or the solver; 'failed' the solver found nothing; 'skipped' solving
    -- disabled, no solver installed, or nothing to seed it with.
    solve_state      TEXT NOT NULL DEFAULT 'pending'
                       CHECK (solve_state IN ('pending', 'ok', 'failed', 'skipped')),
    solver           TEXT,                  -- NULL | 'header' | 'astap'
    solved_at        TEXT,

    -- Optics as recorded (may disagree with the resolved train) -------------
    focal_length_mm REAL,
    pixel_size_um   REAL,
    -- NULL for a colour light: once debayered there is no mosaic left.
    bayer_pattern   TEXT,
    row_order       TEXT CHECK (row_order IN ('BOTTOM-UP', 'TOP-DOWN')),

    -- Provenance and trust ---------------------------------------------------
    software        TEXT,
    telescope_text  TEXT,
    instrument_text TEXT,
    object_text     TEXT,
    imagetyp_text   TEXT,
    filter_text     TEXT,
    -- The tool that calibrated it, when the header gives it away:
    -- 'siril' | 'pixinsight' | 'maxim' | NULL.
    calibrated_by   TEXT,
    -- Integer samples and no sign of calibration anywhere in the header: most
    -- likely a raw light imported by mistake. Flagged on import, never refused —
    -- the heuristic cannot be certain, and you can.
    looks_uncalibrated INTEGER NOT NULL DEFAULT 0 CHECK (looks_uncalibrated IN (0, 1)),
    auto_confidence REAL NOT NULL DEFAULT 1.0 CHECK (auto_confidence BETWEEN 0 AND 1),
    needs_review    INTEGER NOT NULL DEFAULT 0 CHECK (needs_review IN (0, 1)),
    -- Set when the user corrects a field by hand; re-detection must not undo it.
    user_locked     INTEGER NOT NULL DEFAULT 0 CHECK (user_locked IN (0, 1)),

    -- Curation ---------------------------------------------------------------
    rating        INTEGER CHECK (rating BETWEEN 0 AND 5),
    is_rejected   INTEGER NOT NULL DEFAULT 0 CHECK (is_rejected IN (0, 1)),
    reject_reason TEXT,
    thumb_state   TEXT NOT NULL DEFAULT 'pending'
                    CHECK (thumb_state IN ('pending', 'ok', 'failed', 'skipped')),
    thumb_version INTEGER,
    stats_state   TEXT NOT NULL DEFAULT 'pending'
                    CHECK (stats_state IN ('pending', 'ok', 'failed')),

    -- The generated key for finding a master that fits. Every hard equality
    -- the matching rules require -- camera, binning, gain, offset, dimensions,
    -- readout mode -- collapses into this one indexed TEXT comparison. -1
    -- stands in for NULL so two frames with unknown gain match each other but
    -- not gain 0. The expression must stay identical to `masters.calib_sig`
    -- below and to CalibSignature::to_key() in astro-core.
    calib_sig TEXT GENERATED ALWAYS AS (
        camera_id || '|' || bin_x || 'x' || bin_y
                  || '|g' || COALESCE(gain, -1)
                  || '|o' || COALESCE(offset_adu, -1)
                  || '|'  || width_px || 'x' || height_px
                  || '|'  || COALESCE(readout_mode, '')
    ) STORED,

    -- A panel is a panel *of* a target.
    CHECK (panel_id IS NULL OR target_id IS NOT NULL)
);

CREATE INDEX idx_frames_browse     ON frames (target_id, filter_id, date_obs_utc);
CREATE INDEX idx_frames_project    ON frames (target_id, optical_train_id);
CREATE INDEX idx_frames_session    ON frames (session_id, date_obs_utc);
CREATE INDEX idx_frames_panel      ON frames (panel_id);
CREATE INDEX idx_frames_train      ON frames (optical_train_id);
CREATE INDEX idx_frames_sig        ON frames (calib_sig) WHERE deleted_at IS NULL;
-- The same sub calibrated twice is a different file with a different hash, so
-- content dedup cannot see it; this is what the duplicate-capture warning uses.
CREATE INDEX idx_frames_capture    ON frames (camera_id, date_obs_utc);
CREATE INDEX idx_frames_review     ON frames (needs_review) WHERE needs_review = 1;
CREATE INDEX idx_frames_thumb_todo ON frames (thumb_state)  WHERE thumb_state = 'pending';
CREATE INDEX idx_frames_stats_todo ON frames (stats_state)  WHERE stats_state = 'pending';
CREATE INDEX idx_frames_solve_state ON frames (solve_state) WHERE solve_state = 'pending';
-- Finds rows whose file never landed, for the startup janitor.
CREATE INDEX idx_frames_unmaterialized ON frames (materialized) WHERE materialized = 0;
CREATE INDEX idx_frames_deleted    ON frames (deleted_at) WHERE deleted_at IS NOT NULL;

-- ── Raw header archive ──────────────────────────────────────────────────────
--
-- Every card, verbatim. This costs roughly 60 rows of 40 bytes per frame, which
-- is nothing, and it is what saves you when you discover months later that some
-- capture software stashed something useful in a COMMENT — you can re-derive
-- columns after a parser fix without re-reading terabytes off a NAS.

CREATE TABLE frame_headers (
    frame_id   INTEGER NOT NULL REFERENCES frames(id) ON DELETE CASCADE,
    hdu        INTEGER NOT NULL DEFAULT 0,
    card_index INTEGER NOT NULL,
    keyword    TEXT NOT NULL,
    value      TEXT,
    comment    TEXT,
    PRIMARY KEY (frame_id, hdu, card_index)
) WITHOUT ROWID;

CREATE INDEX idx_headers_kw ON frame_headers (keyword, value);

-- ── Quality statistics ──────────────────────────────────────────────────────
--
-- A separate 1:1 table rather than columns on `frames`, because these are
-- produced by a slower pipeline stage under their own
-- detector_version, and keeping them out of `frames` keeps the hot browse row
-- narrow.

CREATE TABLE frame_quality (
    frame_id           INTEGER PRIMARY KEY REFERENCES frames(id) ON DELETE CASCADE,
    star_count         INTEGER,
    hfr_px             REAL,               -- median
    hfr_mad_px         REAL,               -- spread; high means trailed or gusted
    fwhm_px            REAL,
    fwhm_arcsec        REAL,
    eccentricity       REAL,               -- median
    eccentricity_p90   REAL,               -- catches partial trailing
    background_median  REAL,
    background_sigma   REAL,
    snr_estimate       REAL,
    saturated_fraction REAL,
    min_adu            REAL,
    max_adu            REAL,
    mean_adu           REAL,
    detection_bin      INTEGER NOT NULL DEFAULT 1,
    detector_version   INTEGER NOT NULL,
    computed_ms        INTEGER,
    computed_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE INDEX idx_quality_hfr   ON frame_quality (hfr_px);
CREATE INDEX idx_quality_ecc   ON frame_quality (eccentricity);
CREATE INDEX idx_quality_stars ON frame_quality (star_count);

-- ── Projects ────────────────────────────────────────────────────────────────
--
-- A project is one target shot through one optical train: the frames that
-- integrate together. The same object through a different scope or camera is a
-- different data set, so it is a different project.
--
-- Frames do not carry a project_id. A project *is* the pair (target, train), so
-- a column would be a second copy of two values the frame already holds, and
-- every edit that touches either one — reassigning a target, accepting a field
-- suggestion, merging two trains — would have to remember to update it. The
-- row here only holds what the pair cannot: a name and notes.
--
-- The two triggers keep "every identified frame has a project row" true without
-- any code path having to remember it. `deleted_at` is in the update list
-- because restoring from the trash is an UPDATE, and the project may have been
-- deleted while the frame sat there. They use INSERT OR IGNORE; an outer
-- `INSERT OR REPLACE INTO frames` would override that, so nothing should use one.

CREATE TABLE projects (
    id               INTEGER PRIMARY KEY,
    target_id        INTEGER NOT NULL REFERENCES targets(id)        ON DELETE CASCADE,
    optical_train_id INTEGER NOT NULL REFERENCES optical_trains(id) ON DELETE CASCADE,
    -- NULL shows as '<target> · <train>'.
    name             TEXT,
    notes            TEXT,
    created_at       TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (target_id, optical_train_id)
);

CREATE INDEX idx_projects_train ON projects (optical_train_id);

CREATE TRIGGER trg_frames_project_ai AFTER INSERT ON frames
WHEN NEW.target_id IS NOT NULL
BEGIN
    INSERT OR IGNORE INTO projects (target_id, optical_train_id)
    VALUES (NEW.target_id, NEW.optical_train_id);
END;

CREATE TRIGGER trg_frames_project_au AFTER UPDATE OF target_id, optical_train_id, deleted_at ON frames
WHEN NEW.target_id IS NOT NULL
BEGIN
    INSERT OR IGNORE INTO projects (target_id, optical_train_id)
    VALUES (NEW.target_id, NEW.optical_train_id);
END;

-- ── Masters ─────────────────────────────────────────────────────────────────
--
-- The master bias and master dark library, shared by every session and every
-- project. Bias and darks describe the camera — its read pattern and its
-- thermal signal at a given gain, offset, temperature and exposure — so one
-- master dark serves any night shot with the same settings. That is why they
-- are kept, and why nothing here belongs to a session.
--
-- Flats are not here. A flat describes one night's optics (dust, focus,
-- rotation), it was applied before the lights were imported, and keeping it
-- would only invite reusing it where it does not fit.
--
-- Masters are imported, never built: the stacking happened in the same tool
-- that calibrated the lights. Files live under data/masters/, named by hash.

CREATE TABLE masters (
    id                 INTEGER PRIMARY KEY,
    master_type        TEXT NOT NULL CHECK (master_type IN ('bias', 'dark')),
    name               TEXT,
    path               TEXT NOT NULL UNIQUE,
    content_hash       TEXT NOT NULL UNIQUE,
    file_size          INTEGER NOT NULL,
    original_path      TEXT,
    camera_id          INTEGER NOT NULL REFERENCES cameras(id) ON DELETE RESTRICT,
    bin_x              INTEGER NOT NULL DEFAULT 1,
    bin_y              INTEGER NOT NULL DEFAULT 1,
    gain               INTEGER,
    offset_adu         INTEGER,
    readout_mode       TEXT,
    width_px           INTEGER NOT NULL,
    height_px          INTEGER NOT NULL,
    exposure_s         REAL,
    -- SET-TEMP when the header has it; `ccd_temp_c` is the measured sensor
    -- temperature, which is all an uncooled camera's dark can be compared on.
    set_temp_c         REAL,
    ccd_temp_c         REAL,
    temp_source        TEXT NOT NULL DEFAULT 'none' CHECK (temp_source IN ('set', 'ccd', 'user', 'none')),
    mean_level_adu     REAL,
    -- Nothing in a FITS header reliably says whether a master dark had its bias
    -- removed, so this is set by the user at import.
    is_bias_subtracted INTEGER NOT NULL DEFAULT 0 CHECK (is_bias_subtracted IN (0, 1)),
    is_scalable        INTEGER NOT NULL DEFAULT 0 CHECK (is_scalable IN (0, 1)),
    source_frame_count INTEGER,
    built_by           TEXT NOT NULL DEFAULT 'imported',  -- 'siril', 'pixinsight', 'wbpp', ...
    obs_start_utc      TEXT,
    obs_end_utc        TEXT,
    bitpix             INTEGER,
    bayer_pattern      TEXT CHECK (bayer_pattern IN ('RGGB', 'BGGR', 'GRBG', 'GBRG')),
    row_order          TEXT CHECK (row_order IN ('BOTTOM-UP', 'TOP-DOWN')),
    thumb_state        TEXT NOT NULL DEFAULT 'pending'
                         CHECK (thumb_state IN ('pending', 'ok', 'failed', 'skipped')),
    -- A retired master stays downloadable but is never suggested.
    is_retired         INTEGER NOT NULL DEFAULT 0 CHECK (is_retired IN (0, 1)),
    notes              TEXT,
    created_at         TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),

    -- Same expression as frames.calib_sig, over identically named columns, so
    -- "masters that fit these lights" is one indexed equality.
    calib_sig TEXT GENERATED ALWAYS AS (
        camera_id || '|' || bin_x || 'x' || bin_y
                  || '|g' || COALESCE(gain, -1)
                  || '|o' || COALESCE(offset_adu, -1)
                  || '|'  || width_px || 'x' || height_px
                  || '|'  || COALESCE(readout_mode, '')
    ) STORED,

    -- The physics: scaling a dark to a different exposure scales its bias
    -- pedestal too, which is wrong. Only a bias-subtracted dark can be scaled.
    CHECK (is_scalable = 0 OR is_bias_subtracted = 1),
    CHECK (is_scalable = 0 OR master_type = 'dark'),
    -- A dark is defined by its exposure; one without is unmatchable. COALESCE
    -- because a CHECK that evaluates to NULL passes.
    CHECK (master_type <> 'dark' OR COALESCE(exposure_s, 0) > 0)
);

CREATE INDEX idx_masters_lookup ON masters (master_type, calib_sig, is_retired);
CREATE INDEX idx_masters_camera ON masters (camera_id);

-- Every card of a master's header, verbatim, like frame_headers.
CREATE TABLE master_headers (
    master_id  INTEGER NOT NULL REFERENCES masters(id) ON DELETE CASCADE,
    card_index INTEGER NOT NULL,
    keyword    TEXT NOT NULL,
    value      TEXT,
    comment    TEXT,
    PRIMARY KEY (master_id, card_index)
) WITHOUT ROWID;

-- ── Ingest bookkeeping ──────────────────────────────────────────────────────

CREATE TABLE ingest_jobs (
    id          INTEGER PRIMARY KEY,
    kind        TEXT NOT NULL CHECK (kind IN ('scan', 'upload')),
    root_path   TEXT,
    -- Copy is the default and the source is left alone. Deleting the source is
    -- opt-in per job, only ever happens after the destination file's hash has
    -- been re-verified, and never touches a file that was skipped.
    delete_source INTEGER NOT NULL DEFAULT 0 CHECK (delete_source IN (0, 1)),
    -- A job that held frames back is not done, it is paused mid-question.
    state       TEXT NOT NULL CHECK (state IN
                  ('queued', 'discovering', 'running', 'needs_confirmation',
                   'done', 'failed', 'cancelled')),
    total       INTEGER NOT NULL DEFAULT 0,
    processed   INTEGER NOT NULL DEFAULT 0,
    imported    INTEGER NOT NULL DEFAULT 0,
    duplicates  INTEGER NOT NULL DEFAULT 0,
    skipped     INTEGER NOT NULL DEFAULT 0,
    failed      INTEGER NOT NULL DEFAULT 0,
    held        INTEGER NOT NULL DEFAULT 0,
    -- Imported, but with something worth a look: a night that disagrees with
    -- the session, a light that looks uncalibrated, a sub already archived.
    warnings    INTEGER NOT NULL DEFAULT 0,
    error       TEXT,
    created_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    started_at  TEXT,
    finished_at TEXT,

    -- Per-job overrides. Header metadata is not always usable: OBJECT is often a
    -- sequence name or blank, DATE-OBS is occasionally missing, and whether a
    -- set of frames is a mosaic cannot be decided from coordinates alone. Stored
    -- on the job so the import history stays self-describing.
    override_target   TEXT,
    -- Local civil date of the evening, 'YYYY-MM-DD'. Forces session assignment,
    -- and supplies an observation date for frames whose header carries none.
    override_night_of TEXT,
    -- When 1, a pointing outside every known panel creates a new panel.
    override_mosaic   INTEGER NOT NULL DEFAULT 0 CHECK (override_mosaic IN (0, 1)),
    -- For the layout where each panel was captured into its own directory.
    override_panel    INTEGER,
    override_session  INTEGER REFERENCES sessions(id) ON DELETE SET NULL,
    -- When 0, a frame whose train disagrees with the target session is held for
    -- confirmation instead of committed.
    confirm_mismatch  INTEGER NOT NULL DEFAULT 0 CHECK (confirm_mismatch IN (0, 1))
);

CREATE INDEX idx_jobs_created ON ingest_jobs (created_at DESC);

CREATE TABLE ingest_items (
    id           INTEGER PRIMARY KEY,
    job_id       INTEGER NOT NULL REFERENCES ingest_jobs(id) ON DELETE CASCADE,
    -- For a held upload this is the retained staging copy, so confirming never
    -- asks the browser to send the bytes again.
    source_path  TEXT NOT NULL,
    content_hash TEXT,
    state        TEXT NOT NULL CHECK (state IN
                   ('committed', 'duplicate', 'held', 'failed', 'skipped')),
    frame_id     INTEGER REFERENCES frames(id) ON DELETE SET NULL,
    stage_failed TEXT,
    -- Why it was skipped, held or failed.
    error        TEXT,
    -- What is worth a look about an item that *was* imported, one per line.
    warning      TEXT,
    attempts     INTEGER NOT NULL DEFAULT 0,
    updated_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE INDEX        idx_items_job_state ON ingest_items (job_id, state);
-- Makes re-running a job idempotent at the item level.
CREATE UNIQUE INDEX uq_items_job_src    ON ingest_items (job_id, source_path);

-- Every time we see a file we already hold. Recorded rather than silently
-- ignored so the import summary can say "412 already in library" and point at
-- where they came from.
CREATE TABLE duplicate_sightings (
    id           INTEGER PRIMARY KEY,
    content_hash TEXT NOT NULL,
    frame_id     INTEGER REFERENCES frames(id) ON DELETE CASCADE,
    source_path  TEXT NOT NULL,
    seen_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE INDEX idx_dupes_hash ON duplicate_sightings (content_hash);

-- ── Field identification ────────────────────────────────────────────────────
--
-- A light's target comes almost entirely from the OBJECT card, the least
-- trustworthy field in a FITS header. When it is useless, where the telescope
-- pointed (from the header's WCS or a plate solve) is matched against a bundled
-- catalogue, and the result is offered as a *suggestion* a human accepts.
--
-- dso_catalog is a reference table, deliberately separate from targets: targets
-- is the list of objects you are imaging, the catalogue the list of objects
-- that exist. Merging them would put fifteen thousand rows in every target
-- dropdown and break find_target_by_position, which is only meaningful because
-- it insists on exactly one hit in the cone.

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

-- One live suggestion per frame. The runners-up live in the alternatives JSON,
-- which is what the rename dropdown reads.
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
    -- An open suggestion has to be *of* something. A rejection does not: "do
    -- not ask me about this field again" is worth recording on its own.
    CHECK (state = 'rejected' OR catalog_id IS NOT NULL OR target_id IS NOT NULL)
);

CREATE INDEX idx_suggestions_state ON frame_target_suggestions (state)
    WHERE state = 'open';

-- ── Convenience views ───────────────────────────────────────────────────────
--
-- None of them show what is in the trash.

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
    pr.id   AS project_id,
    COALESCE(pr.name, t.name || ' · ' || ot.name) AS project_name,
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
JOIN      optical_trains ot ON ot.id = f.optical_train_id
LEFT JOIN targets        t  ON t.id  = f.target_id
LEFT JOIN projects       pr ON pr.target_id = f.target_id
                           AND pr.optical_train_id = f.optical_train_id
LEFT JOIN mosaic_panels  p  ON p.id  = f.panel_id
LEFT JOIN filters        fi ON fi.id = f.filter_id
LEFT JOIN sessions       s  ON s.id  = f.session_id
LEFT JOIN sites          si ON si.id = s.site_id
LEFT JOIN frame_quality  q  ON q.frame_id = f.id
LEFT JOIN frame_target_suggestions sug ON sug.frame_id = f.id AND sug.state = 'open'
LEFT JOIN dso_catalog    d  ON d.id  = sug.catalog_id
WHERE f.deleted_at IS NULL;

-- The number people actually want: how much integration do I have, broken down
-- the way they think about it.
CREATE VIEW v_integration_summary AS
SELECT
    pr.id AS project_id,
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
LEFT JOIN projects       pr ON pr.target_id = f.target_id
                           AND pr.optical_train_id = f.optical_train_id
LEFT JOIN mosaic_panels  p  ON p.id  = f.panel_id
LEFT JOIN filters        fi ON fi.id = f.filter_id
LEFT JOIN optical_trains ot ON ot.id = f.optical_train_id
WHERE f.deleted_at IS NULL
GROUP BY f.target_id, f.panel_id, f.filter_id, f.optical_train_id;

-- One row per project, including ones with no live frames left.
CREATE VIEW v_project_summary AS
SELECT
    pr.id,
    pr.target_id,
    pr.optical_train_id,
    pr.name,
    pr.notes,
    pr.created_at,
    COALESCE(pr.name, t.name || ' · ' || ot.name) AS display_name,
    t.name             AS target_name,
    t.is_mosaic,
    ot.name            AS train_name,
    ot.camera_id,
    c.name             AS camera_name,
    COUNT(f.id)        AS frame_count,
    COALESCE(SUM(CASE WHEN f.is_rejected = 0 THEN f.exposure_s END), 0) AS kept_exposure_s,
    COALESCE(SUM(f.is_rejected), 0)  AS rejected_count,
    COUNT(DISTINCT f.session_id)     AS session_count,
    COUNT(DISTINCT f.filter_id)      AS filter_count,
    MIN(f.date_obs_utc)              AS first_obs_utc,
    MAX(f.date_obs_utc)              AS last_obs_utc
FROM projects pr
JOIN      targets        t  ON t.id  = pr.target_id
JOIN      optical_trains ot ON ot.id = pr.optical_train_id
JOIN      cameras        c  ON c.id  = ot.camera_id
LEFT JOIN frames         f  ON f.target_id = pr.target_id
                           AND f.optical_train_id = pr.optical_train_id
                           AND f.deleted_at IS NULL
GROUP BY pr.id;
