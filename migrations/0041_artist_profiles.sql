-- Each artist has its own quality and metadata profile. The defaults only decide what new artists get.
CREATE FUNCTION default_quality_profile() RETURNS BIGINT LANGUAGE sql STABLE AS $$
    SELECT id FROM quality_profiles
    ORDER BY id::text = coalesce((SELECT value FROM settings WHERE key = 'search.profile'), '') DESC, id LIMIT 1
$$;
-- NULL only on an install without any quality profile.
ALTER TABLE artists ADD COLUMN quality_profile_id BIGINT DEFAULT default_quality_profile() REFERENCES quality_profiles(id);

-- Which albums monitoring can pick: those of one of `types` and without a label in `exclude`.
CREATE TABLE metadata_profiles (
    id      BIGSERIAL PRIMARY KEY,
    name    TEXT NOT NULL UNIQUE,
    types   TEXT[] NOT NULL,
    exclude TEXT[] NOT NULL
);
-- The first one is the old default from the settings page.
INSERT INTO metadata_profiles (name, types, exclude) VALUES ('Standard',
    coalesce((SELECT string_to_array(value, ',') FROM settings WHERE key = 'monitor.types'), '{Album,EP,Single}'),
    coalesce((SELECT string_to_array(value, ',') FROM settings WHERE key = 'monitor.exclude'), '{}'));
DELETE FROM settings WHERE key IN ('monitor.types', 'monitor.exclude');

CREATE FUNCTION default_metadata_profile() RETURNS BIGINT LANGUAGE sql STABLE AS $$
    SELECT id FROM metadata_profiles
    ORDER BY id::text = coalesce((SELECT value FROM settings WHERE key = 'monitor.profile'), '') DESC, id LIMIT 1
$$;
ALTER TABLE artists ADD COLUMN metadata_profile_id BIGINT NOT NULL DEFAULT default_metadata_profile() REFERENCES metadata_profiles(id);

-- Every other filter an artist had becomes a profile, named after what it does.
CREATE TEMP TABLE own_filters AS
SELECT a.id, ARRAY(SELECT unnest(coalesce(a.monitor_types, s.types)) ORDER BY 1) AS types,
       ARRAY(SELECT unnest(coalesce(a.exclude_secondary, s.exclude)) ORDER BY 1) AS exclude
FROM artists a, metadata_profiles s
WHERE a.monitor_types IS NOT NULL OR a.exclude_secondary IS NOT NULL;
DELETE FROM own_filters o USING metadata_profiles s
WHERE o.types = ARRAY(SELECT unnest(s.types) ORDER BY 1) AND o.exclude = ARRAY(SELECT unnest(s.exclude) ORDER BY 1);
INSERT INTO metadata_profiles (name, types, exclude)
SELECT DISTINCT coalesce(nullif(array_to_string(types, ', '), ''), 'No types') || coalesce(' without ' || nullif(array_to_string(exclude, ', '), ''), ''), types, exclude
FROM own_filters;
UPDATE artists a SET metadata_profile_id = p.id
FROM own_filters o JOIN metadata_profiles p ON p.types = o.types AND p.exclude = o.exclude AND p.name <> 'Standard' WHERE o.id = a.id;
DROP TABLE own_filters;
ALTER TABLE artists DROP COLUMN monitor_types, DROP COLUMN exclude_secondary;
