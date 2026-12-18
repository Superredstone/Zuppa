-- Set once the tracklist was fetched, so albums with no tracks are not fetched again.
ALTER TABLE release_groups ADD COLUMN tracks_fetched BOOLEAN NOT NULL DEFAULT false;

-- Cached MusicBrainz tracklists, filled on the first album view.
CREATE TABLE tracks (
    release_group_id BIGINT NOT NULL REFERENCES release_groups(id) ON DELETE CASCADE,
    disc         INT NOT NULL,
    position     INT NOT NULL,
    title        TEXT NOT NULL,
    recording_id TEXT NOT NULL,
    PRIMARY KEY (release_group_id, disc, position)
);

-- Cached artist photos and album covers; NULL data means the source has none.
CREATE TABLE images (
    key          TEXT PRIMARY KEY,
    data         BYTEA,
    content_type TEXT NOT NULL DEFAULT ''
);
