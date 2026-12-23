-- What each source of similar artists answered, in its order (0 = most similar).
CREATE TABLE similar_artists (
    artist_id BIGINT NOT NULL REFERENCES artists(id) ON DELETE CASCADE,
    source    TEXT NOT NULL,
    mbid      UUID NOT NULL,
    name      TEXT NOT NULL,
    position  INT NOT NULL,
    PRIMARY KEY (artist_id, source, mbid)
);

-- When a source was last asked about an artist; it may have known none.
CREATE TABLE similar_fetches (
    artist_id  BIGINT NOT NULL REFERENCES artists(id) ON DELETE CASCADE,
    source     TEXT NOT NULL,
    fetched_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (artist_id, source)
);

-- Suggestions the user is not interested in.
CREATE TABLE hidden_suggestions (mbid UUID PRIMARY KEY);
