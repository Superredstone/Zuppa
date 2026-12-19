-- Names the user chose to ignore in "Found in your library", stored as norm_name keys.
CREATE TABLE ignored_artist_names (key TEXT PRIMARY KEY);

-- Same normalization the Rust side uses: unaccent, alphanumerics only, lowercase.
CREATE FUNCTION norm_name(t TEXT) RETURNS TEXT LANGUAGE sql STABLE AS
$$ SELECT lower(regexp_replace(unaccent(t), '[^[:alnum:]]+', '', 'g')) $$;

-- Single artists credited in a tag: split on , ; " / " and feat./ft./featuring (not on & or x, which band names use).
CREATE FUNCTION credit_names(t TEXT) RETURNS SETOF TEXT LANGUAGE sql STABLE AS
$$ SELECT trim(p) FROM regexp_split_to_table(t, '\s*(?:[,;]|\s/\s|\s(?:feat\.?|ft\.?|featuring)\s)\s*', 'i') p WHERE norm_name(p) <> '' $$;
