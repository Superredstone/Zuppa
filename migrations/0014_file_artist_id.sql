-- MusicBrainz album-artist (else track-artist) ID from the tags; the first one when several are tagged.
ALTER TABLE files ADD COLUMN mb_artist_id UUID;
