-- Audio properties, so an album's current quality can be told apart (MP3 320 vs V0, FLAC vs FLAC 24bit).
ALTER TABLE files ADD COLUMN bitrate INT, ADD COLUMN bit_depth INT;

-- Upgrade albums until they reach this format of the profile; NULL = upgrades off.
ALTER TABLE quality_profiles ADD COLUMN upgrade_until BIGINT REFERENCES formats (id) ON DELETE SET NULL;

-- 'upgrade': imported into a staging folder, waiting for the user to replace the album's old files.
ALTER TABLE downloads DROP CONSTRAINT downloads_state_check;
ALTER TABLE downloads ADD CONSTRAINT downloads_state_check CHECK (state IN ('downloading', 'imported', 'review', 'failed', 'upgrade'));
-- Staged file i goes to target i on Replace.
ALTER TABLE downloads ADD COLUMN staged TEXT[] NOT NULL DEFAULT '{}', ADD COLUMN targets TEXT[] NOT NULL DEFAULT '{}';
