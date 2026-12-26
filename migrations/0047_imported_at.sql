-- When a download reached the library, for the Home page. Older imports only have the time they were grabbed.
ALTER TABLE downloads ADD COLUMN imported_at TIMESTAMPTZ;
UPDATE downloads SET imported_at = added_at WHERE state = 'imported';
