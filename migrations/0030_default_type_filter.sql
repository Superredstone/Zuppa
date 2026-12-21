-- NULL filter = follow the global default (settings monitor.types / monitor.exclude).
ALTER TABLE artists ALTER COLUMN monitor_types DROP NOT NULL, ALTER COLUMN monitor_types DROP DEFAULT,
    ALTER COLUMN exclude_secondary DROP NOT NULL, ALTER COLUMN exclude_secondary DROP DEFAULT;
UPDATE artists SET monitor_types = NULL, exclude_secondary = NULL
 WHERE monitor_types = '{Album,EP,Single}' AND exclude_secondary = '{}';
