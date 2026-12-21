-- Track and disc totals from tags, so incomplete albums can be spotted without fetching tracklists.
ALTER TABLE files ADD COLUMN track_total INT, ADD COLUMN disc_total INT;
