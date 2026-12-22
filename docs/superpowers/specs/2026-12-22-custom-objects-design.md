# Custom artists, albums, singles and songs (issue #50)

## Why

Add a release by hand so it can be searched, downloaded and imported before MusicBrainz lists it.

## Behavior

- **Artists page:** "Add custom artist" asks for a name.
- **Artist page (any artist):** "Add custom album" asks for title, type (Album, EP, Single) and release date.
  The date is required because automatic search skips undated albums. The album starts monitored.
- **Album page (any album):** "Add song" asks for disc, number, title and optional length. A disc/number already in use is an error.
- Custom artists, albums and songs can be edited in the same form that adds them, with the same checks. Official items stay
  read-only: a refresh would undo the change. A rename keeps accepted file matches; files change only through the Rename page.
- MCP tools add, edit and remove custom items with the same checks, and `list_songs` shows a tracklist. MCP can't ask for
  confirmation, so an artist with albums or an album with an unfinished download is not removed.
- Custom albums and songs have a Remove button that leaves files on disk. Artists use the existing Delete.
- Custom items cause no refresh, date, tracklist, cover or photo requests. Their pages hide Refresh and the
  MusicBrainz link; image upload still works.
- A refresh never deletes a custom album. When the source lists an album with the same artist, type and normalized
  title, the custom album becomes the official one: it keeps its files, downloads, monitoring and uploaded cover, and the
  official tracklist replaces the typed one.

## Approaches

1. **A `custom` flag and a random UUID in `mbid` (chosen).** Existing queries and pages keep working.
2. Separate tables: every page and query would have to read both.
3. Nullable `mbid`: all code that expects an ID would change.

## Not included

- Editing official items, or moving an album to another artist.
- MCP token permission levels, or deleting files through MCP.
- Linking a custom artist to its official entry automatically: names alone are too ambiguous, so the user picks the entry.

## Known limit

If the official title differs (for example "Deluxe"), the albums do not match and both are shown.

## Checks

Unit tests for form validation. In the dev stack: a custom album survives a refresh, is matched to the official one
with its files, downloads, monitoring and cover kept, and can be searched and imported.
