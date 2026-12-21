-- A cover the user picked or uploaded: kept at full size and used for album folders on import.
ALTER TABLE images ADD COLUMN manual BOOLEAN NOT NULL DEFAULT false;
