-- Any number of download clients; `kind` picks the protocol (only 'qbittorrent' so far, add kinds here).
CREATE TABLE download_clients (
    id       BIGSERIAL PRIMARY KEY,
    kind     TEXT NOT NULL CHECK (kind IN ('qbittorrent')),
    name     TEXT NOT NULL UNIQUE,
    url      TEXT NOT NULL,
    username TEXT NOT NULL DEFAULT '',
    password TEXT NOT NULL DEFAULT '',
    enabled  BOOLEAN NOT NULL DEFAULT true
);

-- Move the single qBittorrent from settings.
INSERT INTO download_clients (kind, name, url, username, password)
SELECT 'qbittorrent', 'qBittorrent', u.value, coalesce(n.value, ''), coalesce(p.value, '')
FROM settings u
LEFT JOIN settings n ON n.key = 'qbittorrent.username'
LEFT JOIN settings p ON p.key = 'qbittorrent.password'
WHERE u.key = 'qbittorrent.url';
DELETE FROM settings WHERE key LIKE 'qbittorrent.%';

-- Which client got each download.
ALTER TABLE downloads ADD COLUMN client_id BIGINT REFERENCES download_clients(id) ON DELETE SET NULL;
UPDATE downloads SET client_id = (SELECT min(id) FROM download_clients);
