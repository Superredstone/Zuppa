-- User-editable formats: title keywords identify them (checked in position order); size limits are MB per file.
-- The fallback format matches titles no other format matches.
CREATE TABLE formats (
    id BIGSERIAL PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    keywords TEXT[] NOT NULL DEFAULT '{}',
    min_mb INT,
    max_mb INT,
    position INT NOT NULL,
    fallback BOOLEAN NOT NULL DEFAULT false
);

INSERT INTO formats (name, keywords, min_mb, max_mb, position, fallback) VALUES
    ('FLAC 24bit', '{24bit,24 bit,hi res,hires,24 96,24 192}', 30, 300, 1, false),
    ('FLAC', '{flac,lossless}', 10, 150, 2, false),
    ('MP3 320', '{320}', 4, 30, 3, false),
    ('MP3 V0', '{v0}', 3, 25, 4, false),
    ('AAC', '{aac,m4a}', 2, 30, 5, false),
    ('OGG', '{ogg,vorbis}', 2, 30, 6, false),
    ('MP3', '{mp3}', 1, 25, 7, false),
    ('Unlabeled', '{}', NULL, NULL, 8, true);

-- Profiles now list format ids, best first.
ALTER TABLE quality_profiles ADD COLUMN format_ids BIGINT[] NOT NULL DEFAULT '{}';
UPDATE quality_profiles p SET format_ids = ARRAY(
    SELECT f.id FROM unnest(p.formats) WITH ORDINALITY AS u(k, n)
    JOIN formats f ON f.name = CASE u.k WHEN 'flac' THEN 'FLAC' WHEN '320' THEN 'MP3 320' WHEN 'v0' THEN 'MP3 V0'
                                       WHEN 'mp3' THEN 'MP3' ELSE 'Unlabeled' END
    ORDER BY u.n);
ALTER TABLE quality_profiles DROP COLUMN formats;
