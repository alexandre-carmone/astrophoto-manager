-- Per-job import overrides.
--
-- Header metadata is not always usable: OBJECT is frequently a sequence name or
-- blank, DATE-OBS is occasionally missing entirely, and whether a set of frames
-- is a mosaic cannot be decided from coordinates alone (reframing a target
-- between sessions looks identical). Rather than guess, let the user assert
-- these when they already know the answer.
--
-- Stored on the job rather than passed only in memory so the import history
-- stays self-describing: "these 300 frames were filed as M 31 because I said so".

ALTER TABLE ingest_jobs ADD COLUMN override_target TEXT;
-- Local civil date of the evening, 'YYYY-MM-DD'. Forces session assignment, and
-- supplies an observation date for frames whose header carries none.
ALTER TABLE ingest_jobs ADD COLUMN override_night_of TEXT;
-- When 1, a pointing that falls outside every known panel creates a new panel
-- instead of attaching to the nearest one and asking for review.
ALTER TABLE ingest_jobs ADD COLUMN override_mosaic INTEGER NOT NULL DEFAULT 0
    CHECK (override_mosaic IN (0, 1));
