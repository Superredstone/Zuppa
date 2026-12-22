-- Cached images are now also written to library folders, so refetch the old thumbnails at full size.
DELETE FROM images WHERE NOT manual AND data IS NOT NULL;
