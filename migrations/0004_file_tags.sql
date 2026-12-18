-- Tags as read from the file; NULL when missing.
ALTER TABLE files
    ADD COLUMN artist TEXT,
    ADD COLUMN album_artist TEXT,
    ADD COLUMN album TEXT,
    ADD COLUMN title TEXT,
    ADD COLUMN track INT,
    ADD COLUMN disc INT,
    ADD COLUMN year TEXT,
    ADD COLUMN mb_recording_id TEXT,
    ADD COLUMN mb_release_group_id TEXT;
