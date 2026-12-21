-- Albums a refresh finds come in monitored when the artist has this on.
ALTER TABLE artists ADD COLUMN monitor_new BOOLEAN NOT NULL DEFAULT false;
