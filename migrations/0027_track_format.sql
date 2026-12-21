-- MusicBrainz medium format (CD, 12" Vinyl, ...) of each track's disc, for the {medium} rename placeholder.
ALTER TABLE tracks ADD COLUMN format TEXT;

-- Installs that saved the old default get the new one, which puts multi-disc albums in a folder per disc.
UPDATE settings SET value = '{artist}/{album} ({year})/{medium}/{artist} - {album} - {track} - {title}'
WHERE key = 'library.rename_template' AND value = '{artist}/{album} ({year})/{artist} - {album} - {track} - {title}';
