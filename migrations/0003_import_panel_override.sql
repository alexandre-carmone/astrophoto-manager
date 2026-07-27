-- Per-job mosaic panel override.
--
-- Capture software records the panel in OBJECT ('M 31-1' from the KStars mosaic
-- tool, 'M31 Panel 2' from N.I.N.A.'s framing wizard), and that is read
-- automatically. This is for the cases it does not cover: software that omits it,
-- or the common layout where each panel was captured into its own directory.

ALTER TABLE ingest_jobs ADD COLUMN override_panel INTEGER;
