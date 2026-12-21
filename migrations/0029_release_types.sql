-- MusicBrainz secondary types (Live, Compilation...) per album, and each artist's monitoring filter.
ALTER TABLE release_groups ADD COLUMN secondary_types TEXT[] NOT NULL DEFAULT '{}';
ALTER TABLE artists ADD COLUMN monitor_types TEXT[] NOT NULL DEFAULT '{Album,EP,Single}';
ALTER TABLE artists ADD COLUMN exclude_secondary TEXT[] NOT NULL DEFAULT '{}';
