-- Flats can belong to a mosaic panel.
--
-- The panel lives on the calibration *group* rather than on the individual flat
-- frame, which is the honest place for it: you shoot a set of flats for a panel,
-- and the set is what the matcher reasons about. It also leaves the existing
-- invariant intact — only lights carry a target or panel on the frame row.
--
-- Panel agreement is a strong preference in the flat matcher, not a hard
-- requirement. A flat set is fundamentally a description of the optical train,
-- so unless the camera was rotated or refocused between panels (which the
-- rotation rule already catches) one set is usable everywhere. Refusing to
-- calibrate panel 3 because its flats were never shot would be worse than using
-- panel 1's and saying so.

ALTER TABLE calibration_groups ADD COLUMN panel_id INTEGER
    REFERENCES mosaic_panels(id) ON DELETE SET NULL;
ALTER TABLE calibration_masters ADD COLUMN panel_id INTEGER
    REFERENCES mosaic_panels(id) ON DELETE SET NULL;

-- The panel joins the group's identity, so two panels' flats do not merge into
-- a single set.
DROP INDEX uq_calib_groups;
CREATE UNIQUE INDEX uq_calib_groups ON calibration_groups (
    group_type,
    calib_sig,
    COALESCE(session_id, -1),
    COALESCE(optical_train_id, -1),
    COALESCE(filter_id, -1),
    COALESCE(exposure_s, -1.0),
    COALESCE(set_temp_c, -999.0),
    COALESCE(panel_id, -1)
);

CREATE INDEX idx_groups_panel ON calibration_groups (panel_id);
