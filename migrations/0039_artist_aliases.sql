-- Other spellings and short names from the metadata source; filled by each refresh.
ALTER TABLE artists ADD COLUMN aliases TEXT[] NOT NULL DEFAULT '{}';
