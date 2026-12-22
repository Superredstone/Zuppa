-- Added by hand; `mbid` is then a random UUID that no metadata source knows.
ALTER TABLE artists ADD COLUMN custom BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE release_groups ADD COLUMN custom BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE tracks ADD COLUMN custom BOOLEAN NOT NULL DEFAULT false;
