-- Review queue decisions, kept across rescans because match_files recomputes matches from scratch:
-- a user-picked album (wins over every automatic match) or "skip" (never matched or organized).
ALTER TABLE files
    ADD COLUMN manual_release_group_id BIGINT REFERENCES release_groups(id) ON DELETE SET NULL,
    ADD COLUMN ignored BOOLEAN NOT NULL DEFAULT false;
