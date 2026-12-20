-- What the last automatic or one-click search found for an album, shown on the Wanted page.
ALTER TABLE release_groups ADD COLUMN last_search_at TIMESTAMPTZ, ADD COLUMN last_search_note TEXT;
