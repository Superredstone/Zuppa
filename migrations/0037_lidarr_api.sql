-- Lidarr's API needs a number for each track, and tags; Zuppa itself doesn't use the tags.
ALTER TABLE tracks ADD COLUMN id BIGSERIAL UNIQUE;
CREATE TABLE tags (id BIGSERIAL PRIMARY KEY, label TEXT NOT NULL UNIQUE);
CREATE TABLE artist_tags (
    artist_id BIGINT NOT NULL REFERENCES artists(id) ON DELETE CASCADE,
    tag_id    BIGINT NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    PRIMARY KEY (artist_id, tag_id)
);
