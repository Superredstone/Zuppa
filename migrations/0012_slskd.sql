ALTER TABLE download_clients DROP CONSTRAINT download_clients_kind_check;
ALTER TABLE download_clients ADD CONSTRAINT download_clients_kind_check CHECK (kind IN ('qbittorrent', 'slskd'));
-- What was sent; slskd downloads are found again by the user and folder in their link.
ALTER TABLE downloads ADD COLUMN link TEXT NOT NULL DEFAULT '';
