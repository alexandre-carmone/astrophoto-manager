-- Astrophoto Manager — initial schema.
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

-- ── Meta / settings ─────────────────────────────────────────────────────────
--
-- One key/value table rather than a settings table per domain: there are about
-- twenty knobs total, and typed accessors in Rust give back the type safety.

CREATE TABLE meta (
    key        TEXT PRIMARY KEY,
    value      TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

INSERT INTO meta (key, value) VALUES
    ('schema_version',            '1'),
    ('matcher_version',           '1'),
    ('detector_version',          '1'),
    ('thumb_version',             '1'),
    -- Calibration matching thresholds; see astro-core::calibration::MatchConfig
    -- for what each one means and why it defaults where it does.
    ('dark_temp_tolerance_c',        '1.0'),
    ('dark_temp_tolerance_derived_c','2.0'),
    ('uncooled_temp_tolerance_c',    '3.0'),
    ('dark_max_age_days',            '365'),
    ('dark_exposure_tolerance',      '0.02'),
    ('flat_max_age_days',            '14'),
    ('flat_rotation_tolerance_deg',  '2.0'),
    -- Fraction of the frame's field of view within which two pointings are
    -- considered the same mosaic panel. 0.30 sits comfortably above any dither
    -- (tens of pixels) and below any sane mosaic step (panels overlap 10-20%,
    -- so their centres are at least 0.8 x FOV apart).
    ('mosaic_panel_fov_fraction',    '0.30');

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

-- A sentinel row so sessions.site_id can be NOT NULL. SQLite treats NULLs as
-- distinct in UNIQUE constraints, so a nullable site_id would silently permit
-- duplicate sessions for the same night.
INSERT INTO sites (id, name, timezone, notes)
VALUES (1, 'Unknown site', 'UTC', 'Fallback for frames whose headers carry no site coordinates.');

CREATE TABLE sessions (
    id                  INTEGER PRIMARY KEY,
    -- The local civil date of the *evening* the session began. Computed as the
    -- local date of (observation time - 12h), so a night that crosses midnight
    -- stays one session and dawn flats land with the lights they belong to.
    night_of            TEXT NOT NULL,
    site_id             INTEGER NOT NULL REFERENCES sites(id) ON DELETE RESTRICT,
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
    UNIQUE (night_of, site_id)
);

CREATE INDEX idx_sessions_night ON sessions (night_of DESC);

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
    -- THE dark-reuse discriminator. A cooled camera holds a commanded setpoint,
    -- so its darks are reusable across nights; an uncooled one tracks ambient,
    -- so its darks are only valid within the session they were shot in.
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
-- can move between rigs. Flats key on (train, filter), so a filter physically
-- swapped between trains relies on a train_events row to invalidate the old flats.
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
-- This exists so filter_id is NEVER NULL on lights and flats. The flat matcher
-- joins on filter equality, and in SQL `NULL = NULL` is NULL, not true — a
-- nullable filter would silently drop every flat match on an OSC rig.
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

-- The optical train is the unit flats attach to: the same camera on a different
-- scope, or the same scope with a different reducer, has different vignetting
-- and different dust.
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
    -- Always 0 on auto-creation. A spuriously duplicated train silently orphans
    -- every flat shot through the original, so first sight demands confirmation.
    is_confirmed              INTEGER NOT NULL DEFAULT 0 CHECK (is_confirmed IN (0, 1)),
    created_at                TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    retired_at                TEXT
);

CREATE INDEX idx_trains_camera ON optical_trains (camera_id);

-- Flat invalidation markers. An age limit is a heuristic; a user saying "I took
-- the imaging train apart on Tuesday" is ground truth, and the matcher treats it
-- as a hard rejection for any flat on the other side of it.
CREATE TABLE train_events (
    id               INTEGER PRIMARY KEY,
    optical_train_id INTEGER NOT NULL REFERENCES optical_trains(id) ON DELETE CASCADE,
    occurred_at      TEXT NOT NULL,
    kind             TEXT NOT NULL CHECK (kind IN
                       ('disassembled', 'cleaned', 'rotated', 'spacing_changed', 'other')),
    note             TEXT,
    created_at       TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE INDEX idx_train_events ON train_events (optical_train_id, occurred_at);

-- ── Calibration groups ──────────────────────────────────────────────────────
--
-- Declared before `frames` because frames reference them.
--
-- A group is a raw set: "the 30 darks you shot at 300s / -10C / gain 100 that
-- night". It gets a stable id so a calibration assignment can point at it even
-- before a master has been built.
--
-- The uniqueness key includes session_id, which is where the cooled/uncooled
-- distinction is encoded in the data model rather than in application code:
-- uncooled dark groups are created WITH a session_id (so each night gets its own
-- group and cross-session reuse is structurally impossible), while cooled dark
-- groups are created with session_id NULL (so one group accumulates frames
-- across nights and forms the reusable dark library).

CREATE TABLE calibration_groups (
    id               INTEGER PRIMARY KEY,
    group_type       TEXT NOT NULL CHECK (group_type IN ('dark', 'bias', 'flat', 'darkflat')),
    calib_sig        TEXT NOT NULL,
    camera_id        INTEGER NOT NULL REFERENCES cameras(id) ON DELETE CASCADE,
    session_id       INTEGER REFERENCES sessions(id) ON DELETE SET NULL,
    optical_train_id INTEGER REFERENCES optical_trains(id) ON DELETE SET NULL,  -- flats
    filter_id        INTEGER REFERENCES filters(id),                            -- flats
    exposure_s       REAL,
    set_temp_c       REAL,
    frame_count      INTEGER NOT NULL DEFAULT 0,
    first_obs_utc    TEXT,
    last_obs_utc     TEXT,
    mean_level_adu   REAL,                 -- flats: for the exposure-level sanity check
    rotation_deg     REAL,                 -- flats: dust motes rotate with the train
    is_retired       INTEGER NOT NULL DEFAULT 0 CHECK (is_retired IN (0, 1)),
    created_at       TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

-- SQLite cannot put expressions in a table-level UNIQUE constraint, so the
-- COALESCE-based key has to be a unique index. The sentinels (-1, -999) exist
-- because NULLs compare distinct, which would let duplicate groups accumulate.
CREATE UNIQUE INDEX uq_calib_groups ON calibration_groups (
    group_type,
    calib_sig,
    COALESCE(session_id, -1),
    COALESCE(optical_train_id, -1),
    COALESCE(filter_id, -1),
    COALESCE(exposure_s, -1.0),
    COALESCE(set_temp_c, -999.0)
);

CREATE INDEX idx_groups_lookup ON calibration_groups (group_type, calib_sig, is_retired);

-- ── Frames ──────────────────────────────────────────────────────────────────
--
-- One table for all five frame types, rather than one table per type.
--
-- Around 90% of the columns are shared (storage identity, camera, binning, gain,
-- offset, dimensions, temperature, timestamps). More importantly, the calibration
-- matcher is fundamentally a self-join of lights against calibration rows on the
-- same signature columns; with per-type tables that becomes a four-way UNION
-- whose column lists must be kept in lockstep forever. Dedup by content hash,
-- "where is this file", re-thumbnailing and orphan sweeps are all single-table
-- operations here.
--
-- The cost is nullable type-specific columns, which the CHECK constraints at the
-- bottom keep honest, and per-type index selectivity, which the partial indexes
-- recover.

CREATE TABLE frames (
    id         INTEGER PRIMARY KEY,
    frame_type TEXT NOT NULL CHECK (frame_type IN ('light', 'dark', 'flat', 'bias', 'darkflat')),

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

    -- Resolved context ------------------------------------------------------
    session_id       INTEGER REFERENCES sessions(id)       ON DELETE SET NULL,
    optical_train_id INTEGER REFERENCES optical_trains(id) ON DELETE SET NULL,
    camera_id        INTEGER NOT NULL REFERENCES cameras(id) ON DELETE RESTRICT,
    target_id        INTEGER REFERENCES targets(id)        ON DELETE SET NULL,
    panel_id         INTEGER REFERENCES mosaic_panels(id)  ON DELETE SET NULL,
    filter_id        INTEGER REFERENCES filters(id),

    -- Acquisition parameters (the calibration-critical block) ---------------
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
    set_temp_c   REAL,
    ccd_temp_c   REAL,
    temp_source  TEXT NOT NULL DEFAULT 'none' CHECK (temp_source IN ('set', 'ccd', 'user', 'none')),

    -- Cropped readout origin. Without it a subframe cannot be matched against
    -- full-frame calibration, because we would not know where to crop.
    roi_x        INTEGER,
    roi_y        INTEGER,

    -- Pointing and geometry (lights) ----------------------------------------
    ra_j2000_deg     REAL,
    dec_j2000_deg    REAL,
    coord_source     TEXT NOT NULL DEFAULT 'none'
                       CHECK (coord_source IN ('wcs', 'radec', 'objct', 'user', 'none')),
    rotation_deg     REAL,
    pixel_scale_asec REAL,
    fov_w_deg        REAL,
    fov_h_deg        REAL,
    airmass          REAL,
    altitude_deg     REAL,
    azimuth_deg      REAL,

    -- Optics as recorded (may disagree with the resolved train) -------------
    focal_length_mm REAL,
    pixel_size_um   REAL,
    bayer_pattern   TEXT,
    row_order       TEXT CHECK (row_order IN ('BOTTOM-UP', 'TOP-DOWN')),

    -- Provenance and trust ---------------------------------------------------
    software        TEXT,
    telescope_text  TEXT,
    instrument_text TEXT,
    object_text     TEXT,
    imagetyp_text   TEXT,
    filter_text     TEXT,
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
                    CHECK (stats_state IN ('pending', 'ok', 'failed', 'na')),

    calibration_group_id INTEGER REFERENCES calibration_groups(id) ON DELETE SET NULL,

    -- The generated join key for calibration matching. Every hard equality the
    -- matcher requires -- camera, binning, gain, offset, dimensions, readout
    -- mode -- collapses into this one indexed TEXT comparison. -1 stands in for
    -- NULL so two frames with unknown gain match each other but not gain 0.
    -- The format must stay identical to CalibSignature::to_key() in astro-core.
    calib_sig TEXT GENERATED ALWAYS AS (
        camera_id || '|' || bin_x || 'x' || bin_y
                  || '|g' || COALESCE(gain, -1)
                  || '|o' || COALESCE(offset_adu, -1)
                  || '|'  || width_px || 'x' || height_px
                  || '|'  || COALESCE(readout_mode, '')
    ) STORED,

    -- Integrity guards -------------------------------------------------------
    -- Only lights point at a target or a panel: darks and bias are properties of
    -- the camera, and flats belong to the optical train, not to the object.
    CHECK (frame_type = 'light' OR (target_id IS NULL AND panel_id IS NULL)),
    -- Darks and bias are taken with the shutter closed, so a filter is meaningless.
    CHECK (frame_type IN ('light', 'flat', 'darkflat') OR filter_id IS NULL),
    -- A "bias" with a one-second exposure is a mislabelled dark.
    CHECK (frame_type <> 'bias' OR exposure_s < 1.0)
);

-- Partial indexes give the matcher per-type selectivity in a single table.
CREATE INDEX idx_frames_dark_lookup ON frames (calib_sig, exposure_s, set_temp_c, date_obs_utc)
    WHERE frame_type = 'dark' AND is_rejected = 0;
CREATE INDEX idx_frames_bias_lookup ON frames (calib_sig, date_obs_utc)
    WHERE frame_type = 'bias' AND is_rejected = 0;
CREATE INDEX idx_frames_flat_lookup ON frames (optical_train_id, filter_id, calib_sig, date_obs_utc)
    WHERE frame_type = 'flat' AND is_rejected = 0;
CREATE INDEX idx_frames_light_browse ON frames (target_id, filter_id, date_obs_utc)
    WHERE frame_type = 'light';
CREATE INDEX idx_frames_session    ON frames (session_id, frame_type);
CREATE INDEX idx_frames_panel      ON frames (panel_id);
CREATE INDEX idx_frames_train      ON frames (optical_train_id, frame_type);
CREATE INDEX idx_frames_group      ON frames (calibration_group_id);
CREATE INDEX idx_frames_review     ON frames (needs_review) WHERE needs_review = 1;
CREATE INDEX idx_frames_thumb_todo ON frames (thumb_state)  WHERE thumb_state = 'pending';
CREATE INDEX idx_frames_stats_todo ON frames (stats_state)  WHERE stats_state = 'pending';
-- Finds rows whose file never landed, for the startup janitor.
CREATE INDEX idx_frames_unmaterialized ON frames (materialized) WHERE materialized = 0;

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
-- A separate 1:1 table rather than columns on `frames`, because only lights have
-- these, they are produced by a slower pipeline stage under their own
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

-- ── Calibration masters ─────────────────────────────────────────────────────

CREATE TABLE calibration_masters (
    id                 INTEGER PRIMARY KEY,
    master_type        TEXT NOT NULL CHECK (master_type IN ('dark', 'bias', 'flat', 'darkflat')),
    name               TEXT,
    path               TEXT NOT NULL UNIQUE,
    content_hash       TEXT NOT NULL UNIQUE,
    file_size          INTEGER NOT NULL,
    camera_id          INTEGER NOT NULL REFERENCES cameras(id) ON DELETE RESTRICT,
    optical_train_id   INTEGER REFERENCES optical_trains(id),   -- flats / darkflats
    filter_id          INTEGER REFERENCES filters(id),          -- flats / darkflats
    session_id         INTEGER REFERENCES sessions(id),         -- provenance
    source_group_id    INTEGER REFERENCES calibration_groups(id) ON DELETE SET NULL,
    calib_sig          TEXT NOT NULL,
    bin_x              INTEGER NOT NULL,
    bin_y              INTEGER NOT NULL,
    gain               INTEGER,
    offset_adu         INTEGER,
    readout_mode       TEXT,
    width_px           INTEGER NOT NULL,
    height_px          INTEGER NOT NULL,
    exposure_s         REAL,
    set_temp_c         REAL,
    rotation_deg       REAL,
    mean_level_adu     REAL,
    -- Nothing in a FITS header reliably says whether a master dark had its bias
    -- removed, so this is set by the user at import.
    is_bias_subtracted INTEGER NOT NULL DEFAULT 0 CHECK (is_bias_subtracted IN (0, 1)),
    is_scalable        INTEGER NOT NULL DEFAULT 0 CHECK (is_scalable IN (0, 1)),
    source_frame_count INTEGER,
    built_by           TEXT,               -- 'imported', 'siril', 'pixinsight', 'wbpp', ...
    obs_start_utc      TEXT,
    obs_end_utc        TEXT,
    valid_from         TEXT,               -- explicit user override of the age heuristic
    valid_until        TEXT,
    is_retired         INTEGER NOT NULL DEFAULT 0 CHECK (is_retired IN (0, 1)),
    notes              TEXT,
    created_at         TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    -- The physics: scaling a dark to a different exposure scales its bias
    -- pedestal too, which is wrong. Only a bias-subtracted master can be scaled.
    CHECK (is_scalable = 0 OR is_bias_subtracted = 1)
);

CREATE INDEX idx_masters_lookup ON calibration_masters (master_type, calib_sig, is_retired);
CREATE INDEX idx_masters_flat   ON calibration_masters (optical_train_id, filter_id)
    WHERE master_type = 'flat';

CREATE TABLE master_source_frames (
    master_id INTEGER NOT NULL REFERENCES calibration_masters(id) ON DELETE CASCADE,
    frame_id  INTEGER NOT NULL REFERENCES frames(id) ON DELETE CASCADE,
    PRIMARY KEY (master_id, frame_id)
) WITHOUT ROWID;

-- ── Frame ↔ calibration assignments ─────────────────────────────────────────

CREATE TABLE calibration_assignments (
    id              INTEGER PRIMARY KEY,
    light_frame_id  INTEGER NOT NULL REFERENCES frames(id) ON DELETE CASCADE,
    role            TEXT NOT NULL CHECK (role IN ('bias', 'dark', 'flat', 'darkflat')),
    master_id       INTEGER REFERENCES calibration_masters(id) ON DELETE CASCADE,
    group_id        INTEGER REFERENCES calibration_groups(id)  ON DELETE CASCADE,
    score           REAL NOT NULL,          -- sum of penalties; lower is better, 0 is perfect
    reasons_json    TEXT NOT NULL DEFAULT '[]',
    is_manual       INTEGER NOT NULL DEFAULT 0 CHECK (is_manual IN (0, 1)),
    -- Protects a deliberate choice from being clobbered by the next re-match run.
    is_pinned       INTEGER NOT NULL DEFAULT 0 CHECK (is_pinned IN (0, 1)),
    matcher_version INTEGER NOT NULL,
    matched_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    -- Exactly one target: a built master, or the raw group it would be built
    -- from. Never both, never neither.
    CHECK ((master_id IS NULL) <> (group_id IS NULL))
);

CREATE UNIQUE INDEX uq_assignment    ON calibration_assignments (light_frame_id, role);
CREATE INDEX        idx_assign_master ON calibration_assignments (master_id);
CREATE INDEX        idx_assign_group  ON calibration_assignments (group_id);

-- ── Ingest bookkeeping ──────────────────────────────────────────────────────

CREATE TABLE ingest_jobs (
    id          INTEGER PRIMARY KEY,
    kind        TEXT NOT NULL CHECK (kind IN ('scan', 'upload')),
    root_path   TEXT,
    -- Copy is the default and the source is left alone. Deleting the source is
    -- opt-in per job, and only ever happens after the destination file's hash
    -- has been re-verified.
    delete_source INTEGER NOT NULL DEFAULT 0 CHECK (delete_source IN (0, 1)),
    state       TEXT NOT NULL CHECK (state IN
                  ('queued', 'discovering', 'running', 'done', 'failed', 'cancelled')),
    total       INTEGER NOT NULL DEFAULT 0,
    processed   INTEGER NOT NULL DEFAULT 0,
    imported    INTEGER NOT NULL DEFAULT 0,
    duplicates  INTEGER NOT NULL DEFAULT 0,
    skipped     INTEGER NOT NULL DEFAULT 0,
    failed      INTEGER NOT NULL DEFAULT 0,
    error       TEXT,
    created_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    started_at  TEXT,
    finished_at TEXT
);

CREATE INDEX idx_jobs_created ON ingest_jobs (created_at DESC);

CREATE TABLE ingest_items (
    id           INTEGER PRIMARY KEY,
    job_id       INTEGER NOT NULL REFERENCES ingest_jobs(id) ON DELETE CASCADE,
    source_path  TEXT NOT NULL,
    content_hash TEXT,
    state        TEXT NOT NULL CHECK (state IN
                   ('discovered', 'hashing', 'duplicate', 'parsing', 'resolved',
                    'staged', 'committed', 'failed', 'skipped')),
    frame_id     INTEGER REFERENCES frames(id) ON DELETE SET NULL,
    stage_failed TEXT,
    error        TEXT,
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

-- ── Convenience views ───────────────────────────────────────────────────────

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
LEFT JOIN frame_quality  q  ON q.frame_id = f.id;

-- The number people actually want: how much integration do I have, broken down
-- the way they think about it.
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
WHERE f.frame_type = 'light'
GROUP BY f.target_id, f.panel_id, f.filter_id, f.optical_train_id;
