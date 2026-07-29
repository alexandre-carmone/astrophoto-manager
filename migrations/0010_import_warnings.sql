-- A frame whose night disagrees with its session is no longer held: putting a
-- stray night into a session you named is a thing people do on purpose, and
-- stopping the whole upload to ask made the common case pay for the rare one. It
-- is imported and flagged instead, so this counts what was flagged.
--
-- The reasons themselves live on `ingest_items.error` alongside the item, the
-- same place a skip or a failure keeps its explanation.
ALTER TABLE ingest_jobs ADD COLUMN warnings INTEGER NOT NULL DEFAULT 0;
