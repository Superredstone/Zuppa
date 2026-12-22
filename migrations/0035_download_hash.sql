-- The torrent's info hash (hex), which finds it in qBittorrent; replaces the `zuppa:<id>` tags. Empty for slskd.
ALTER TABLE downloads ADD COLUMN hash TEXT NOT NULL DEFAULT '';
