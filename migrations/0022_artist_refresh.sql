-- NULL until the first refresh, so existing artists get refreshed on the next daily pass.
ALTER TABLE artists ADD COLUMN refreshed_at TIMESTAMPTZ;
