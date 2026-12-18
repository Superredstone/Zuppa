CREATE TABLE artists (
    id         BIGSERIAL PRIMARY KEY,
    mbid       UUID NOT NULL UNIQUE,
    name       TEXT NOT NULL,
    sort_name  TEXT NOT NULL,
    disambiguation TEXT NOT NULL DEFAULT '',
    added_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE release_groups (
    id           BIGSERIAL PRIMARY KEY,
    mbid         UUID NOT NULL UNIQUE,
    artist_id    BIGINT NOT NULL REFERENCES artists(id) ON DELETE CASCADE,
    title        TEXT NOT NULL,
    primary_type TEXT NOT NULL DEFAULT '',
    first_release_date TEXT NOT NULL DEFAULT '',
    monitored    BOOLEAN NOT NULL DEFAULT false
);

CREATE INDEX release_groups_artist ON release_groups (artist_id);

-- Mirror of audio files under the library path; matching to tracks comes with the tagging engine.
CREATE TABLE files (
    id      BIGSERIAL PRIMARY KEY,
    path    TEXT NOT NULL UNIQUE,
    size    BIGINT NOT NULL,
    format  TEXT NOT NULL,
    seen_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
