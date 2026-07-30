-- Calibration becomes session-owned.
--
-- Until now the data model deliberately shared calibration across nights. A bias
-- group was created with `session_id` NULL so every night's bias frames piled
-- into one reusable set, and a *cooled* camera's dark group was created the same
-- way — that was the dark library, and `0001`'s comment on `uq_calib_groups`
-- describes it at length. The matcher then reused those sets for any light whose
-- signature matched.
--
-- The library is now session-owned instead: a session's calibration frames, its
-- groups and its masters belong to that session and serve nothing else. Two
-- reasons, in the order they matter.
--
--   * **What a night produced is answerable.** With sharing, "which frames
--     calibrated this light" could reach into sets shot months apart, and a
--     session was no longer a self-contained thing to archive, hand over or
--     delete. Ownership makes the session the unit it already looks like on disk.
--   * **Reuse becomes explicit.** Using last month's master dark is still
--     supported, but it is now an act: you *copy* that master into the session
--     that needs it, and the copy is a real file with its own provenance cards
--     naming the master it came from. Nothing is reused by accident because the
--     signatures happened to line up.
--
-- The rule lives in three places, all of which have to agree: `ingest.rs` stamps
-- `session_id` onto every calibration group it creates, `astro_core::calibration`
-- refuses a candidate from another session for every role, and this migration
-- splits the sets that were built under the old rule.
--
-- Nothing here is destructive. Frames are repointed, groups are split, and the
-- old shared group rows are retired rather than deleted so an assignment or a
-- master that still references one keeps resolving.

-- ── 1. Split the shared groups, one new group per contributing session ───────
--
-- Column order follows the table as it stands after 0004 added `panel_id`, and
-- every value is copied from the shared parent except `session_id` and the three
-- counters, which are recomputed from the frames that actually land in each part.

-- OR IGNORE because a session-scoped part can already exist: a camera whose
-- `is_cooled` flag was corrected between two imports has both a shared dark group
-- and a session-scoped one for the same key. The repoint below then finds the
-- existing row, which is the right destination either way.
INSERT OR IGNORE INTO calibration_groups
    (group_type, calib_sig, camera_id, session_id, optical_train_id, filter_id,
     exposure_s, set_temp_c, frame_count, first_obs_utc, last_obs_utc,
     mean_level_adu, rotation_deg, is_retired, created_at, panel_id)
SELECT g.group_type, g.calib_sig, g.camera_id, f.session_id, g.optical_train_id,
       g.filter_id, g.exposure_s, g.set_temp_c, COUNT(*),
       MIN(f.date_obs_utc), MAX(f.date_obs_utc),
       g.mean_level_adu, g.rotation_deg, 0, g.created_at, g.panel_id
  FROM calibration_groups g
  JOIN frames f ON f.calibration_group_id = g.id
 WHERE g.session_id IS NULL
   AND f.session_id IS NOT NULL
   AND f.deleted_at IS NULL
 GROUP BY g.id, f.session_id;

-- Repoint the frames onto their session's part. The join is on the full
-- uniqueness key of `uq_calib_groups` plus the session, which is exactly what
-- identifies the row inserted above.
UPDATE frames SET calibration_group_id = (
    SELECT n.id FROM calibration_groups n
     WHERE n.session_id      =  frames.session_id
       AND n.group_type      =  (SELECT o.group_type FROM calibration_groups o
                                  WHERE o.id = frames.calibration_group_id)
       AND n.calib_sig       =  (SELECT o.calib_sig FROM calibration_groups o
                                  WHERE o.id = frames.calibration_group_id)
       AND COALESCE(n.optical_train_id, -1) = (SELECT COALESCE(o.optical_train_id, -1)
                                                 FROM calibration_groups o
                                                WHERE o.id = frames.calibration_group_id)
       AND COALESCE(n.filter_id, -1)        = (SELECT COALESCE(o.filter_id, -1)
                                                 FROM calibration_groups o
                                                WHERE o.id = frames.calibration_group_id)
       AND COALESCE(n.exposure_s, -1.0)     = (SELECT COALESCE(o.exposure_s, -1.0)
                                                 FROM calibration_groups o
                                                WHERE o.id = frames.calibration_group_id)
       AND COALESCE(n.set_temp_c, -999.0)   = (SELECT COALESCE(o.set_temp_c, -999.0)
                                                 FROM calibration_groups o
                                                WHERE o.id = frames.calibration_group_id)
       AND COALESCE(n.panel_id, -1)         = (SELECT COALESCE(o.panel_id, -1)
                                                 FROM calibration_groups o
                                                WHERE o.id = frames.calibration_group_id)
)
WHERE session_id IS NOT NULL
  AND calibration_group_id IN (SELECT id FROM calibration_groups WHERE session_id IS NULL);

-- ── 2. Retire what is left of the shared groups ─────────────────────────────
--
-- Retired, not deleted: `calibration_assignments.group_id` and
-- `calibration_masters.source_group_id` may point at one, and the provenance of
-- an already-calibrated light has to stay answerable. A retired group is invisible
-- to the matcher and to stacking, which is the whole effect we need.
UPDATE calibration_groups SET is_retired = 1 WHERE session_id IS NULL;

-- One recount for every group, shared or not: the frames moved above changed
-- membership on both sides, and `frame_count` feeds the matcher's thin-set
-- penalty. Same statement `trash.rs` uses after a restore.
UPDATE calibration_groups
   SET frame_count = (SELECT COUNT(*) FROM frames f
                       WHERE f.calibration_group_id = calibration_groups.id
                         AND f.deleted_at IS NULL);

-- ── 3. Give every master a session ──────────────────────────────────────────
--
-- A master built by `stackjob` from a shared group inherited that group's NULL.
-- Its session is recoverable from the frames it was built from, when they all
-- came from one — which is the case for a master built from a single night's
-- import, and not for one built from the accumulated dark library. The
-- ambiguous ones keep their NULL and are simply not matched: the matcher refuses
-- a candidate that belongs to no session, and the UI offers to copy it into the
-- session that wants it, which is the same act as reusing anyone else's master.
UPDATE calibration_masters
   SET session_id = (
        SELECT MIN(f.session_id)
          FROM master_source_frames msf
          JOIN frames f ON f.id = msf.frame_id
         WHERE msf.master_id = calibration_masters.id
           AND f.session_id IS NOT NULL
        -- HAVING with no GROUP BY tests the whole set: unless the sources agree
        -- on one session the subquery returns no row, the assignment writes NULL,
        -- and the master stays unowned rather than being filed under a guess.
        HAVING COUNT(DISTINCT f.session_id) = 1)
 WHERE session_id IS NULL;

-- ── 4. Where a copy came from ───────────────────────────────────────────────
--
-- Set on the copy, never on the original. The file itself also records it — the
-- copy's header carries `MSTRCOPY` and `COPYHASH` — but the column is what the UI
-- reads to say "copied from #41" without opening a quarter-gigabyte file.
--
-- ON DELETE SET NULL rather than CASCADE: deleting the master somebody copied
-- from must not delete the copy, which is an independent file owned by another
-- session. Losing the pointer is the correct amount of damage.
ALTER TABLE calibration_masters ADD COLUMN copied_from_master_id INTEGER
    REFERENCES calibration_masters(id) ON DELETE SET NULL;

CREATE INDEX idx_masters_session ON calibration_masters (session_id, master_type)
    WHERE is_retired = 0;
CREATE INDEX idx_groups_session  ON calibration_groups  (session_id, group_type)
    WHERE is_retired = 0;
