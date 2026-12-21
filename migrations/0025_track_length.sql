ALTER TABLE tracks ADD COLUMN length_ms INT;
-- Cached tracklists have no length: drop them so they are fetched again on next view.
DELETE FROM tracks;
UPDATE release_groups SET tracks_fetched = false;
