-- Indexers pushed by Prowlarr through the Lidarr-compatible API keep the JSON Prowlarr sent,
-- returned as-is so Prowlarr sees no change on its next sync. NULL for indexers added by hand.
ALTER TABLE indexers ADD COLUMN prowlarr TEXT;
