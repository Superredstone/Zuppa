-- Ordered allowed formats, best first; keys match torznab::FORMATS. The active one is the search.profile setting.
CREATE TABLE quality_profiles (
    id BIGSERIAL PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    formats TEXT[] NOT NULL
);

INSERT INTO quality_profiles (name, formats) VALUES
    ('Lossless preferred', '{flac,320,v0,mp3}'),
    ('Lossless only', '{flac}'),
    ('Anything', '{flac,320,v0,mp3,unknown}');

-- Pick the profile closest to the old minimum quality, then drop it.
INSERT INTO settings (key, value)
SELECT 'search.profile', id::text FROM quality_profiles
WHERE name = CASE (SELECT value FROM settings WHERE key = 'search.min_score')
    WHEN '300' THEN 'Lossless only' WHEN '0' THEN 'Anything' ELSE 'Lossless preferred' END
ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value;
DELETE FROM settings WHERE key = 'search.min_score';
