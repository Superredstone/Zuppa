# Milestones

- [x] **Skeleton:** Axum, Askama, SQLx migrations, auth, Docker Compose with Postgres, Bulma base layout.
- [x] **Library:** MusicBrainz artist search/add, album monitoring, scanner for existing files.
- [x] **Tagging engine:** lofty read/write, AcoustID matching, rename templates with preview.
- [x] **Review queue UI** for low-confidence matches.
- [x] **Fetching:** Torznab search, result scoring, send to qBittorrent or slskd (any number of clients), download polling.
- [x] **Auto-import:** finished download → match → tag → hardlink. Full loop end to end.
- [x] **Quality profiles:** editable formats with size limits, multiple ranked profiles.
- [x] **Upgrades:** per-profile "upgrade until" target; each upgrade is staged and waits for Replace/Discard.
- [x] **Notifications:** any number of ntfy, Discord, email and webhook targets, each with its own events; new kinds plug in as one file.
- [x] **Media-server hooks:** Jellyfin/Emby, Plex and Navidrome/Subsonic rescan after imports, upgrades and renames.
- [x] **Logs page:** info, warnings and errors saved in Postgres, filter and search, kept for a set number of days.
- [x] **Wanted page:** missing albums and upgrades grouped by artist, each with why it is still missing and one-click Find it, Choose and Don't want; an Incomplete tab lists albums with missing tracks.
- [x] **Extras:** file watching (`notify`) for manual drops into the library (finished downloads are found by polling the clients every 30s), cover art and artist photos saved into library folders that have none (or always, with a setting).
- [x] **Custom items:** artists, albums, singles and songs added by hand before MusicBrainz lists them; they can be edited and removed, a custom album becomes the official one once a refresh finds it, and a custom artist can be linked to its official entry.
- [x] **Manual upload:** songs and album folders from the browser, grouped by their tags, each group added to the album you confirm.
- [x] **Release calendar:** monitored albums by month, plus an iCal feed.
- [x] **Suggestions:** artists similar to the monitored ones, those most of them point to first; new sources plug in as one file.
- [x] **MCP server:** AI assistants can read the library, add official artists and albums, set monitoring, search for albums, pick releases, retry and import downloads, take over external torrents, settle the review queue, pick covers and artist photos, and add, edit, link and remove custom items, with tokens that can expire or be read-only.
- [x] **YouTube Music:** album search and downloads through yt-dlp, and one song or a whole album from a pasted link.
- [x] **Retag:** tags suggested from the album's tracklist for a song, an album or the library, written only for the songs you accept.
- [x] **REST API:** versioned, with its own keys, covering what the MCP tools do.
- [x] **Lidarr API:** the parts of Lidarr's API other programs use, so Prowlarr and dashboards can connect to Zuppa.
- [x] **Root folders:** any number of music folders, one per artist, with a preview before files move.
- [x] **Metadata profiles:** which release types can be monitored, per artist.
- [x] **Tags:** link artists to the indexers searched for them, with a color of your choice.
- [x] **Themes:** built-in and custom colors, font, shadows and hidden menu pages.

Milestones 2–4 already make Zuppa useful as a tagger/organizer without downloading.
