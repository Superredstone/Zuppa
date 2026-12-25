-- Any color the user picks, as #rrggbb, instead of a Bulma color name; empty = no color.
ALTER TABLE tags DROP CONSTRAINT tags_color_check;
UPDATE tags SET color = '';
ALTER TABLE tags ADD CONSTRAINT tags_color_check CHECK (color ~ '^(#[0-9a-f]{6})?$');
