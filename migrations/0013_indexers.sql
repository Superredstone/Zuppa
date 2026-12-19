-- Any number of Torznab indexers (Prowlarr, Jackett, plain feeds). `ids` picks the Prowlarr indexers
-- searched through a Prowlarr feed (comma-separated); NULL means all of them.
CREATE TABLE indexers (
    id      BIGSERIAL PRIMARY KEY,
    name    TEXT NOT NULL UNIQUE,
    url     TEXT NOT NULL,
    api_key TEXT NOT NULL DEFAULT '',
    enabled BOOLEAN NOT NULL DEFAULT true,
    ids     TEXT
);

-- Move the single indexer from settings.
INSERT INTO indexers (name, url, api_key, ids)
SELECT 'Indexer', u.value, coalesce(k.value, ''), i.value
FROM settings u
LEFT JOIN settings k ON k.key = 'indexer.api_key'
LEFT JOIN settings i ON i.key = 'indexer.ids'
WHERE u.key = 'indexer.url';
DELETE FROM settings WHERE key LIKE 'indexer.%';
