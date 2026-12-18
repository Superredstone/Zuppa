-- Releases sent to qBittorrent, each tagged `zuppa:<id>` there so a finished torrent finds its album.
CREATE TABLE downloads (
    id               BIGSERIAL PRIMARY KEY,
    release_group_id BIGINT NOT NULL REFERENCES release_groups(id) ON DELETE CASCADE,
    title            TEXT NOT NULL,
    state            TEXT NOT NULL DEFAULT 'downloading' CHECK (state IN ('downloading', 'imported', 'review', 'failed')),
    message          TEXT NOT NULL DEFAULT '',
    added_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);
