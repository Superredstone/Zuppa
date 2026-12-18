-- Accent-insensitive name matching ("Sigur Ros" = "Sigur Rós"); trusted extension, no superuser needed.
CREATE EXTENSION IF NOT EXISTS unaccent;

ALTER TABLE files
    ADD COLUMN release_group_id BIGINT REFERENCES release_groups(id) ON DELETE SET NULL,
    ADD COLUMN match_confidence REAL;

CREATE INDEX files_release_group ON files (release_group_id);
