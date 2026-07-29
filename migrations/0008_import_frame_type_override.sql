-- Asserting what a file *is*, at import time.
--
-- The import form has let you override the target, the date and the panel since
-- 0002. The frame type was never on that list, because `IMAGETYP` is usually
-- present and `headers::classify_image_type` already knows every spelling of it
-- we have met. "Usually" is the problem: a DSLR conversion, a SharpCap capture
-- or anything that has been through a script often carries no `IMAGETYP` at all,
-- and `extract_frame_type`'s last resort — reading the directory name — only
-- works when the directory happens to be called `Darks`.
--
-- What happened then was the worst available outcome: the file was **skipped**,
-- with "could not determine whether this is a light, dark, flat or bias", and no
-- way to answer the question. The user knew perfectly well what they had
-- selected; there was simply nowhere to say it. This column is that answer.
--
-- It sits with the other overrides on the job rather than on the item, for the
-- same reason they do: it is a property of what you asked for, so re-opening a
-- finished import still explains itself, and a held job that is later confirmed
-- re-runs with the same assertion.
--
-- ── Why a plain ALTER TABLE is enough here ──────────────────────────────────
--
-- 0005 and 0007 both had to edit `ingest_jobs`'s schema text through
-- `writable_schema`, at some length, because they were *relaxing a CHECK* — and
-- rebuilding the table would have fired the ON DELETE actions of everything
-- referencing it. Neither applies to adding a column. `ALTER TABLE ADD COLUMN`
-- appends to the physical layout and rewrites the stored schema text itself, and
-- SQLite permits a CHECK on an added column (only PRIMARY KEY and UNIQUE are
-- forbidden). So the constraint is declared normally.

ALTER TABLE ingest_jobs ADD COLUMN override_frame_type TEXT
    CHECK (override_frame_type IS NULL OR override_frame_type IN
           ('light', 'dark', 'flat', 'bias', 'darkflat'));

UPDATE meta SET value = '5' WHERE key = 'schema_version';

-- ── Prove it ────────────────────────────────────────────────────────────────
--
-- Cheap here, and it keeps the habit: a migration that changes the schema says
-- so out loud rather than being assumed to have worked.

CREATE TEMP TABLE _schema_guard (ok TEXT NOT NULL CHECK (ok = 'ok'));
INSERT INTO _schema_guard SELECT * FROM pragma_integrity_check;
DROP TABLE _schema_guard;
