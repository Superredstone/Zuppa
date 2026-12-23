-- Music folders. The first one takes the old `library.path` setting; it is the default and can't be removed.
CREATE TABLE root_folders (
    id   BIGSERIAL PRIMARY KEY,
    name TEXT NOT NULL,
    path TEXT NOT NULL UNIQUE
);
INSERT INTO root_folders (name, path)
SELECT 'Music', coalesce((SELECT coalesce(nullif(rtrim(value, '/'), ''), '/') FROM settings WHERE key = 'library.path'), '/data/music');
DELETE FROM settings WHERE key = 'library.path';

-- Where an artist's new files go.
ALTER TABLE artists ADD COLUMN root_folder_id BIGINT NOT NULL DEFAULT 1 REFERENCES root_folders(id);

-- The root folder a file is in. Files in none, as after a change of the first one's path, count as the first one's.
CREATE FUNCTION root_folder_of(file TEXT) RETURNS BIGINT LANGUAGE sql STABLE AS $$
    SELECT coalesce((SELECT id FROM root_folders WHERE starts_with($1, rtrim(path, '/') || '/') LIMIT 1), 1)
$$;
