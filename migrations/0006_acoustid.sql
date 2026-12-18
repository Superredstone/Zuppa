-- AcoustID: fingerprint from fpcalc ('' when fpcalc failed on the file), then the lookup result:
-- best score and the MusicBrainz release-group IDs of its recordings.
ALTER TABLE files
    ADD COLUMN duration INT,
    ADD COLUMN fingerprint TEXT,
    ADD COLUMN acoustid_score REAL,
    ADD COLUMN acoustid_release_groups TEXT[];
