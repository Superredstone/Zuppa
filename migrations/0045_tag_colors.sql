-- A Bulma color name, so that it follows the theme; empty = no color.
ALTER TABLE tags ADD COLUMN color TEXT NOT NULL DEFAULT '' CHECK (color IN ('', 'primary', 'link', 'info', 'success', 'warning', 'danger'));
