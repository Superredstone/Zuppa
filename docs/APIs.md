# Zuppa APIs

Zuppa can be used by other programs in these ways:

| Interface | Address | For | Key |
|---|---|---|---|
| [REST API](#rest-api) | `/api/zuppa/v1` | Scripts, dashboards and other programs | API key, from **Settings → API keys** |
| [MCP server](#mcp-server) | `/mcp` | AI assistants | MCP token, from **Settings → MCP access** |
| [Lidarr-compatible API](#lidarr-compatible-api) | `/api/v1` | Prowlarr, and dashboards and request apps made for Lidarr | Zuppa API key shown on **Settings → Lidarr API** |
| Calendar feed | `/calendar.ics?token=...` | Calendar apps | Token in the link on the Calendar page |

Each has its own key, and a key for one never works for another.

# REST API

## Quick start

1. Create a key under **Settings → API keys**. It is shown only once.
2. Send it with every request:

```bash
KEY=zuppa_api_...

# Look something up
curl -H "Authorization: Bearer $KEY" http://localhost:8080/api/zuppa/v1/artists

# Change something
curl -X PUT -H "Authorization: Bearer $KEY" \
  -d '{"monitored": true}' http://localhost:8080/api/zuppa/v1/albums/15/monitoring
```

## Keys

- Keys start with `zuppa_api_` and go in the `Authorization: Bearer` header. Login cookies and keys in the address are not accepted.
- **Expiry:** a key can have an expiry date. It stops working at the start of that day (UTC).
- **Read-only:** a read-only key can use only the endpoints marked 🔍 below. Any other key can use all of them, which includes starting downloads and removing custom items, so give a program that only reads a read-only key.
- **Removal:** removing a key cuts off access at once.
- Treat a key like a password, and use HTTPS (e.g. a reverse proxy) outside your home network.

No endpoint deletes, replaces or renames files in your music library.

## Versions

The version is part of the address: `/api/zuppa/v1`. `GET /api/zuppa` lists the versions this Zuppa has:

```json
{"data": {"app_version": "0.1.0", "versions": ["v1"], "latest": "v1"}}
```

**These can change within a version**, so programs must cope with them: new endpoints, new optional arguments, new fields in responses, and the wording of messages.

**These need a new version:** removing or renaming an endpoint, argument or field; changing a type or a meaning; making an argument required; changing an error code.

When a new version comes out, the old one keeps working next to it. Its responses then carry a `Deprecation` header, and a `Sunset` header with the date before which it won't be removed.

## Requests

- Values in braces, like `{album_id}`, go in the address.
- `GET` requests take their other arguments from the query string.
- Other methods take them from a JSON object in the body, which can be left out if there are none. If an argument is in both the address and the body, the address wins.
- Lists that come in pages take `offset` and return the total as `found`. The log takes `before` instead.

## Responses

Success is a 2xx status with the result under `data`:

```json
{"data": {"artist_id": 2}}
```

Where `data` is just a sentence, it is meant for people: check the status, not the wording.

Failure has a `code` for programs and a `message` for people:

```json
{"error": {"code": "not_found", "message": "Nothing has this album_id"}}
```

| Status | Code | When |
|---|---|---|
| 400 | `invalid_request` | Bad JSON or arguments (including an `artist_mbid` that doesn't exist), or something Zuppa refuses to do |
| 401 | `unauthorized` | Missing, unknown or expired key |
| 403 | `read_only` | A read-only key on an endpoint that changes something |
| 404 | `not_found` | Unknown endpoint or version, or nothing has the artist, album, download or file id in the address |
| 405 | `method_not_allowed` | The endpoint doesn't take this method |
| 500 | `internal` | Something went wrong in Zuppa; its log has the details |
| 502 | `upstream` | An indexer, download client or metadata source can't be reached, or turned the request down; Zuppa's log has the details |

201 means something was added, and 202 that work goes on in the background.

## Common tasks

**Add an artist and get one album**

1. `GET /lookup/artists?query=...` for the `artist_mbid`
2. `POST /artists` with `"monitor": "none"`
3. `GET /artists/{artist_id}/albums` for the album's `id`
4. `PUT /albums/{album_id}/monitoring`, then `POST /albums/{album_id}/search`

**Pick a release yourself**

1. `GET /albums/{album_id}/releases`
2. `POST /albums/{album_id}/releases/{release_id}/grab`
3. `GET /downloads` to follow it

**Import a download that waits for review**

1. `GET /downloads` for one in state `review` or `failed`
2. `POST /downloads/{download_id}/import-preview`, and check where the files would go
3. `POST /downloads/{download_id}/import` with that `plan_id`

## Endpoints

Paths are relative to `/api/zuppa/v1`. 🔍 = changes nothing, so read-only keys can use it too. Ids and values in the examples are made up or shortened.

### Artists

#### `GET /artists`

🔍 All artists, with album, monitored and wanted counts, and the ids of their root folder and profiles. `custom` ones were added by hand.

```
GET /api/zuppa/v1/artists

200
{"data": [{"id": 2, "name": "Daft Punk", "custom": false, "root_folder_id": 1, "quality_profile_id": 1, "metadata_profile_id": 1, "albums": 67, "monitored": 1, "wanted": 1}]}
```

#### `POST /artists`

Add an artist and its whole album list from the online music database. Monitored albums may be searched for and downloaded automatically. An artist already in Zuppa is left as it is.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `artist_mbid` | body | string | yes | From `GET /lookup/artists` |
| `monitor` | body | string | yes | Albums to monitor: `all`, `future` (not released yet), `missing` (no files yet), `existing` (with files), `first`, `latest` or `none` |
| `monitor_new` | body | boolean | no | Also monitor albums released later; `false` if left out |
| `root_folder_id` | body | integer | no | Where its new downloads go, from `GET /root-folders`. Files already there stay where they are. If left out, the folder where its files are, or else the first one |
| `quality_profile_id` | body | integer | no | From `GET /quality-profiles`. The root folder's if left out |
| `metadata_profile_id` | body | integer | no | From `GET /metadata-profiles`. The root folder's if left out |

```
POST /api/zuppa/v1/artists
{"artist_mbid": "056e4f3e-d505-4dad-8ec1-d04f521cbb56", "monitor": "none"}

201
{"data": {"artist_id": 2, "already_in_library": false}}
```

#### `GET /artists/{artist_id}/albums`

🔍 An artist's albums, oldest first. `first_release_date` can be empty, a year, or a year and month.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `artist_id` | path | integer | yes | Artist id |

```
GET /api/zuppa/v1/artists/2/albums

200
{"data": [{"id": 15, "title": "Discovery", "primary_type": "Album", "first_release_date": "2001-02-26", "monitored": true, "custom": false, "files": 0}]}
```

#### `PUT /artists/{artist_id}/monitoring`

Choose which of an artist's albums are monitored, replacing the current choice, and optionally its root folder and profiles.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `artist_id` | path | integer | yes | Artist id |
| `monitor` | body | string | yes | `all`, `future` (not released yet), `missing` (no files yet), `existing` (with files), `first`, `latest` or `none` |
| `monitor_new` | body | boolean | no | Also monitor albums released later; unchanged if left out |
| `root_folder_id` | body | integer | no | Where its new downloads go, from `GET /root-folders`. Files already there stay where they are. Unchanged if left out |
| `quality_profile_id` | body | integer | no | From `GET /quality-profiles`. Unchanged if left out |
| `metadata_profile_id` | body | integer | no | From `GET /metadata-profiles`. Unchanged if left out |

```
PUT /api/zuppa/v1/artists/2/monitoring
{"monitor": "latest"}

200
{"data": "Saved."}
```

#### `POST /artists/{artist_id}/refresh`

Fetch an official artist's album list again now. Albums the source no longer lists are removed from Zuppa, unless they have files or downloads.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `artist_id` | path | integer | yes | Artist id |

```
POST /api/zuppa/v1/artists/2/refresh

200
{"data": {"albums_added": 0, "albums_removed": 0}}
```

#### `GET /artists/{artist_id}/photos`

🔍 Photos an official artist can get.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `artist_id` | path | integer | yes | Artist id |

```
GET /api/zuppa/v1/artists/2/photos

200
{"data": [{"kind": "Poster", "url": "https://images.lidarr.audio/cache/..."}]}
```

#### `PUT /artists/{artist_id}/photo`

Use one of those photos. Replaces the current photo. One you uploaded can't be brought back.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `artist_id` | path | integer | yes | Artist id |
| `url` | body | string | yes | From `GET /artists/{artist_id}/photos`; other addresses are refused |

```
PUT /api/zuppa/v1/artists/2/photo
{"url": "https://images.lidarr.audio/cache/..."}

200
{"data": "Saved."}
```

### Albums

#### `POST /albums`

Monitor one album from the online music database, adding its artist first if needed. The artist's other albums stay unmonitored. Zuppa may then download this one automatically.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `album_mbid` | body | string | yes | From `GET /lookup/albums` |
| `artist_mbid` | body | string | yes | From the same result |

```
POST /api/zuppa/v1/albums
{"album_mbid": "<album_mbid>", "artist_mbid": "<artist_mbid>"}

201
{"data": {"artist_id": 2, "album_id": 15}}
```

#### `PUT /albums/{album_id}/monitoring`

Start or stop monitoring an album.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `album_id` | path | integer | yes | Album id |
| `monitored` | body | boolean | yes | `true` to monitor, `false` to stop |

```
PUT /api/zuppa/v1/albums/15/monitoring
{"monitored": true}

200
{"data": "Saved."}
```

#### `GET /albums/{album_id}/files`

🔍 An album's files on disk. `match_percent` is how sure Zuppa is that the file belongs to this album.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `album_id` | path | integer | yes | Album id |

```
GET /api/zuppa/v1/albums/15/files

200
{"data": [{"path": "/data/music/Daft Punk/Discovery (2001)/01.flac", "size_mb": 38, "type": "flac", "bitrate_kbps": 1010, "bit_depth": 16, "quality": "FLAC", "disc": 1, "number": 1, "title": "One More Time", "match_percent": 100, "match_confirmed": true}]}
```

#### `GET /albums/{album_id}/covers`

🔍 Covers an official album can get, one per release that has one.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `album_id` | path | integer | yes | Album id |

```
GET /api/zuppa/v1/albums/15/covers

200
{"data": [{"cover_id": "30e45d86-707d-4042-9df5-93724557aadb", "title": "Discovery", "release_date": "2001", "country": "XE", "url": "https://coverartarchive.org/release/30e45d86-707d-4042-9df5-93724557aadb/front-500"}]}
```

#### `PUT /albums/{album_id}/cover`

Use one of those covers. Replaces the current cover. One you uploaded can't be brought back.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `album_id` | path | integer | yes | Album id |
| `cover_id` | body | string | yes | From `GET /albums/{album_id}/covers` |

```
PUT /api/zuppa/v1/albums/15/cover
{"cover_id": "30e45d86-707d-4042-9df5-93724557aadb"}

200
{"data": "Saved."}
```

#### `POST /albums/{album_id}/search`

Search for an album now and download the best result. Answers when the search is done, with the outcome in words. Finding nothing is still a 200.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `album_id` | path | integer | yes | Album id |

```
POST /api/zuppa/v1/albums/15/search

200
{"data": "No results found (1 source couldn't be reached)"}
```

#### `GET /albums/{album_id}/releases`

🔍 Search for an album and list up to 30 results, best first, without downloading. `rejected` says why Zuppa would not pick a result itself. `errors` lists sources that failed. This can take a while.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `album_id` | path | integer | yes | Album id |

```
GET /api/zuppa/v1/albums/15/releases

200
{"data": {"found": 1, "releases": [{"release_id": "7d0c5e0e-8a39-4a0e-9c39-0d8f3f0f6d11", "title": "Daft Punk - Discovery [FLAC]", "size_mb": 412, "seeders": 35, "indexer": "Indexer", "score": 120, "rejected": null}], "errors": []}}
```

#### `POST /albums/{album_id}/releases/{release_id}/grab`

Send one of those results to a download client. Release ids are forgotten when Zuppa restarts or after 500 newer results; list the releases again then.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `album_id` | path | integer | yes | Album id |
| `release_id` | path | string | yes | From `GET /albums/{album_id}/releases` |

```
POST /api/zuppa/v1/albums/15/releases/7d0c5e0e-8a39-4a0e-9c39-0d8f3f0f6d11/grab

200
{"data": "Sent “Daft Punk - Discovery [FLAC]”; follow it in the downloads."}
```

### Songs

#### `GET /albums/{album_id}/songs`

🔍 An album's tracklist.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `album_id` | path | integer | yes | Album id |

```
GET /api/zuppa/v1/albums/15/songs

200
{"data": [{"disc": 1, "number": 1, "title": "One More Time", "length": "5:20", "custom": false}]}
```

#### `POST /albums/{album_id}/songs`

Add a song by hand to any album's tracklist.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `album_id` | path | integer | yes | Album id |
| `number` | body | integer | yes | Track number |
| `title` | body | string | yes | Song title |
| `disc` | body | integer | no | Disc number, 1 if left out |
| `length` | body | string | no | `minutes:seconds`, like `3:05`; empty for unknown |

```
POST /api/zuppa/v1/albums/15/songs
{"number": 15, "title": "Bonus Track", "length": "3:05"}

201
{"data": {"disc": 1, "number": 15}}
```

#### `PATCH /albums/{album_id}/songs/{disc}/{number}`

Change a custom song; what is left out stays as it is.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `album_id` | path | integer | yes | Album id |
| `disc` | path | integer | yes | Current disc number |
| `number` | path | integer | yes | Current track number |
| `title` | body | string | no | New title |
| `length` | body | string | no | `minutes:seconds`, like `3:05`; empty for unknown |
| `new_disc` | body | integer | no | Disc to move it to |
| `new_number` | body | integer | no | Track number to move it to |

```
PATCH /api/zuppa/v1/albums/15/songs/1/15
{"title": "Hidden Track", "new_number": 16}

200
{"data": "Saved."}
```

#### `DELETE /albums/{album_id}/songs/{disc}/{number}`

Take a custom song off the tracklist. Its file stays on disk.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `album_id` | path | integer | yes | Album id |
| `disc` | path | integer | yes | Disc number |
| `number` | path | integer | yes | Track number |

```
DELETE /api/zuppa/v1/albums/15/songs/1/15

200
{"data": "Removed."}
```

### Custom artists and albums

#### `POST /custom-artists`

Add an artist by hand.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `name` | body | string | yes | Artist name |

```
POST /api/zuppa/v1/custom-artists
{"name": "Garage Band"}

201
{"data": {"artist_id": 1}}
```

#### `PATCH /custom-artists/{artist_id}`

Rename a custom artist. Files keep their names until you apply the change on the Rename page.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `artist_id` | path | integer | yes | Artist id |
| `name` | body | string | yes | New name |

```
PATCH /api/zuppa/v1/custom-artists/2
{"name": "Garage Band 2"}

200
{"data": "Saved."}
```

#### `DELETE /custom-artists/{artist_id}`

Remove a custom artist that has no albums. Can't be undone.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `artist_id` | path | integer | yes | Artist id |

```
DELETE /api/zuppa/v1/custom-artists/2

200
{"data": "Removed."}
```

#### `POST /custom-artists/{artist_id}/link`

Merge a custom artist into its official entry, adding that if needed. Can't be undone. Albums with the same type, title and year become one; the others move over as custom albums. Returns the official artist.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `artist_id` | path | integer | yes | Artist id |
| `artist_mbid` | body | string | yes | From `GET /lookup/artists` |

```
POST /api/zuppa/v1/custom-artists/2/link
{"artist_mbid": "056e4f3e-d505-4dad-8ec1-d04f521cbb56"}

200
{"data": {"artist_id": 2}}
```

#### `POST /custom-albums`

Add an album by hand to any artist. It starts monitored, so Zuppa may download it automatically from its release date.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `artist_id` | body | integer | yes | Artist id |
| `title` | body | string | yes | Album title |
| `type` | body | string | yes | `Album`, `EP` or `Single` |
| `release_date` | body | string | yes | `YYYY-MM-DD` |

```
POST /api/zuppa/v1/custom-albums
{"artist_id": 1, "title": "Demo", "type": "EP", "release_date": "2026-01-02"}

201
{"data": {"album_id": 68}}
```

#### `PATCH /custom-albums/{album_id}`

Change a custom album; what is left out stays as it is. Files keep their names until you apply the change on the Rename page.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `album_id` | path | integer | yes | Album id |
| `title` | body | string | no | New title |
| `type` | body | string | no | `Album`, `EP` or `Single` |
| `release_date` | body | string | no | `YYYY-MM-DD` |

```
PATCH /api/zuppa/v1/custom-albums/15
{"title": "Demo Tape"}

200
{"data": "Saved."}
```

#### `DELETE /custom-albums/{album_id}`

Remove a custom album and its songs from Zuppa. Files stay on disk. Can't be undone. Refused while a download of it is unfinished.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `album_id` | path | integer | yes | Album id |

```
DELETE /api/zuppa/v1/custom-albums/15

200
{"data": "Removed."}
```

### Lookup

#### `GET /lookup/artists`

🔍 Search the online music database for artists.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `query` | query | string | yes | Artist name |

```
GET /api/zuppa/v1/lookup/artists?query=daft%20punk

200
{"data": [{"artist_mbid": "056e4f3e-d505-4dad-8ec1-d04f521cbb56", "name": "Daft Punk", "disambiguation": "French electronic duo", "country": null}]}
```

#### `GET /lookup/albums`

🔍 Search the online music database for albums, EPs and singles.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `query` | query | string | yes | Album title, optionally with the artist's name |

```
GET /api/zuppa/v1/lookup/albums?query=discovery

200
{"data": [{"album_mbid": "e52bc79f-0f3e-3473-8642-3cd1601a3997", "title": "Discovery", "type": "Album", "release_date": "1984-07-01", "artist_mbid": "a1684a49-feaa-4150-b758-d9412fc59f12", "artist": "Mike Oldfield"}]}
```

### Wanted and calendar

#### `GET /wanted`

🔍 Monitored albums that need something, and why. Rows can also have `note` and `tracklist_unchecked`.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `tab` | query | string | no | `missing` (released, no files yet; the default), `upgrades` (files below the quality target) or `incomplete` (some tracks missing) |

```
GET /api/zuppa/v1/wanted?tab=missing

200
{"data": [{"album_id": 15, "artist": "Daft Punk", "title": "Discovery", "year": "2001", "status": "Not searched yet", "detail": "Find it now, or let automatic search get it"}]}
```

#### `POST /wanted/search`

Search for every wanted album in the background and download each one's best result. This can download a lot. Call it again during a search to see its progress.

```
POST /api/zuppa/v1/wanted/search

202
{"data": "Search started."}
```

#### `GET /calendar`

🔍 Monitored albums released today or later, by date. A year or month alone means the exact date isn't announced.

```
GET /api/zuppa/v1/calendar

200
{"data": [{"album_id": 91, "artist": "Daft Punk", "title": "New Album", "type": "Album", "release_date": "2027-03-05"}]}
```

### Downloads and imports

#### `GET /downloads`

🔍 The 50 most recent downloads, with live progress under `client` while a download client still has them.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `filter` | query | string | no | Only downloads a client still has that match every term, written as on the Downloads page: `status:stalled -import:imported size:>1gb`. Keys: `name`, `artist`, `album`, `client`, `status`, `import`, `size`, `progress`, `speed`. A plain word matches any name, `-` excludes, and a repeated key means or |

```
GET /api/zuppa/v1/downloads?filter=status:active

200
{"data": {"found": 1, "downloads": [{"download_id": 5, "album_id": 15, "artist": "Daft Punk", "album": "Discovery", "title": "Daft Punk - Discovery [FLAC]", "state": "downloading", "message": "", "added_at": "2026-12-23T06:30:00+00:00", "client": {"name": "qBittorrent", "item": "Daft Punk - Discovery [FLAC]", "status": "Downloading", "progress_percent": 40, "size": "412.0 MB", "speed": "5.0 MB/s", "time_left": "1m 00s"}}], "errors": []}}
```

#### `POST /downloads/{download_id}/retry`

Give up on a download that isn't imported yet, skip that release from now on and search for another. What was already downloaded stays on disk, except files from YouTube. A single song from a YouTube link is downloaded again instead.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `download_id` | path | integer | yes | Download id |

```
POST /api/zuppa/v1/downloads/5/retry

200
{"data": "Taken off the client; searching for another release."}
```

#### `POST /downloads/{download_id}/import-preview`

🔍 Show what importing a finished download would do. Changes nothing.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `download_id` | path | integer | yes | Download id, in state `review` or `failed` |
| `skip` | body | list of strings | no | Files to leave out: their full `from` paths, exactly as an earlier preview shows them |

```
POST /api/zuppa/v1/downloads/5/import-preview
{"skip": []}

200
{"data": {"plan_id": "<plan_id>", "album": "Discovery", "upgrade": false, "files": [{"from": "/data/downloads/Daft Punk - Discovery [FLAC]/01.flac", "to": "/data/music/Daft Punk/Discovery (2001)/01.flac", "tag_changes": [{"tag": "Album", "now": "", "new": "Discovery"}], "tagged_as_other_album": false, "renamed_because": null}]}}
```

#### `POST /downloads/{download_id}/import`

Import a download exactly as previewed. Refused if anything changed since the preview. Never replaces files: if the album already has some, the state is `upgrade` until you choose Replace or Discard on the Downloads page. An import that fails halfway is a 500; the download's `message` in `GET /downloads` says why.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `download_id` | path | integer | yes | Download id |
| `plan_id` | body | string | yes | From the preview, made with the same `skip` |
| `skip` | body | list of strings | no | The same files as in the preview |

```
POST /api/zuppa/v1/downloads/5/import
{"plan_id": "<plan_id>", "skip": []}

200
{"data": {"state": "imported", "message": "14 files imported to /data/music/Daft Punk/Discovery (2001)"}}
```

### Torrents added outside Zuppa

#### `GET /external-torrents`

🔍 Torrents in qBittorrent that were added outside Zuppa, 50 at a time.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `offset` | query | integer | no | Torrents to skip, for the next page |

```
GET /api/zuppa/v1/external-torrents?offset=50

200
{"data": {"found": 51, "torrents": [{"client_id": 1, "client": "qBittorrent", "hash": "<hash>", "name": "Daft Punk - Discovery", "size": "412.0 MB", "status": "Seeding", "progress_percent": 100}], "errors": []}}
```

#### `GET /external-torrents/{client_id}/{hash}/suggestions`

🔍 Albums in Zuppa that such a torrent looks like, best first.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `client_id` | path | integer | yes | From `GET /external-torrents` |
| `hash` | path | string | yes | From `GET /external-torrents` |

```
GET /api/zuppa/v1/external-torrents/1/<hash>/suggestions

200
{"data": [{"album_id": 15, "artist": "Daft Punk", "title": "Discovery", "year": "2001", "has_files": false}]}
```

#### `POST /external-torrents/{client_id}/{hash}/track`

Make such a torrent Zuppa's download of an album. One still downloading is imported when it finishes, if its files are tagged as the album.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `client_id` | path | integer | yes | From `GET /external-torrents` |
| `hash` | path | string | yes | From `GET /external-torrents` |
| `album_id` | body | integer | yes | Album id |

```
POST /api/zuppa/v1/external-torrents/1/<hash>/track
{"album_id": 15}

200
{"data": {"download_id": 6, "next": "Nothing is imported yet: preview the import first."}}
```

### Library and logs

#### `GET /review`

🔍 Files whose album is unsure or unknown, 50 at a time, with Zuppa's guess.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `offset` | query | integer | no | Files to skip, for the next page |

```
GET /api/zuppa/v1/review?offset=0

200
{"data": {"found": 1, "files": [{"file_id": 31, "path": "/data/music/unsorted/01.mp3", "tags": {"artist": "Daft Punk", "album": "Discovry", "title": "One More Time"}, "guess": {"album_id": 15, "title": "Discovery", "match_percent": 71}, "artists": [{"artist_id": 2, "name": "Daft Punk"}]}]}}
```

#### `POST /review/{file_id}`

Accept such a file as an album's, or skip it for good. Changes no files on disk.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `file_id` | path | integer | yes | From `GET /review` |
| `action` | body | string | yes | `accept` or `skip` |
| `album_id` | body | integer | no | The album; needed to accept |

```
POST /api/zuppa/v1/review/31
{"action": "accept", "album_id": 15}

200
{"data": "Saved."}
```

#### `GET /rename-preview`

🔍 Files whose path or tags would change on the Rename page, 50 at a time. Only that page can apply it.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `offset` | query | integer | no | Files to skip, for the next page |

```
GET /api/zuppa/v1/rename-preview?offset=0

200
{"data": {"template": "{artist}/{album} ({year})/{track} - {title}", "matched_files": 1, "found": 1, "files": [{"from": "/data/music/unsorted/01.mp3", "to": "/data/music/Daft Punk/Discovery (2001)/01 - One More Time.mp3", "tag_changes": []}]}}
```

#### `GET /root-folders`

🔍 The music folders. An artist added to one starts with its profiles and tags.

```
GET /api/zuppa/v1/root-folders

200
{"data": [{"id": 1, "name": "Music", "path": "/data/music", "quality_profile_id": 1, "metadata_profile_id": 1, "tags": [], "artists": 63}]}
```

#### `GET /quality-profiles`

🔍 Quality profiles: the `formats` searches may pick, best first. `upgrade_until` is the format upgrades stop at, or `null` for no upgrades.

```
GET /api/zuppa/v1/quality-profiles

200
{"data": [{"id": 1, "name": "Lossless preferred", "is_default": true, "formats": ["FLAC", "MP3 320"], "upgrade_until": "FLAC"}]}
```

#### `GET /metadata-profiles`

🔍 Metadata profiles: the release `types` that can be monitored, without those that have an `exclude`d label.

```
GET /api/zuppa/v1/metadata-profiles

200
{"data": [{"id": 1, "name": "Standard", "is_default": true, "types": ["Album"], "exclude": ["Live"]}]}
```

#### `POST /library/scan`

Read the music folder again in the background. Zuppa already does this by itself when files appear or go.

```
POST /api/zuppa/v1/library/scan

202
{"data": {"status": "Scan queued.", "previous_result": null}}
```

#### `GET /logs`

🔍 Zuppa's log, newest first, up to 100 entries.

| Argument | In | Type | Required | Meaning |
|---|---|---|---|---|
| `level` | query | string | no | Least severe level to include: `info` (everything, the default), `warn` or `error` |
| `query` | query | string | no | Only messages containing this text |
| `before` | query | integer | no | For older entries: the smallest id already seen |

```
GET /api/zuppa/v1/logs?level=warn

200
{"data": [{"id": 7, "time": "2026-12-23 06:25:54", "level": "WARN", "source": "zuppa::downloads", "message": "..."}]}
```

# MCP server

`POST /mcp` speaks the [Model Context Protocol](https://modelcontextprotocol.io) (Streamable HTTP, JSON responses, no event stream) with `Authorization: Bearer <MCP token>`. It offers the same actions as the REST API, as tools. Setup and the list of tools are in the [README](../README.md#-mcp).

MCP tokens have the same expiry and read-only options as API keys. The REST version rules don't apply here: assistants read the current list of tools each time they connect.

# Lidarr-compatible API

`/api/v1` follows [Lidarr's API](https://lidarr.audio/docs/api/), so programs made for Lidarr work with Zuppa: give them Zuppa's URL and the key shown on **Settings → Lidarr API**. In Prowlarr, add Zuppa as a **Lidarr** app. The `v1` is Lidarr's and has nothing to do with the REST API's versions. For your own programs, use the REST API.

**Every request needs the key**, in the `X-Api-Key` header or as `?apikey=` in the URL; without it the answer is a 401. The header is safer, as proxies often log URLs. The key gives full control of the library, except that nothing here deletes music files. **New key** on that page makes the old one stop working at once. Only `GET /ping`, which says nothing but `OK`, works without a key.

| Endpoints under `/api/v1` | Notes |
|---|---|
| `system/status`, `health`, `diskspace` | Says it is Lidarr, as some programs check |
| `rootfolder`, `rootfolder/{id}` | List, add, change and remove. The path can't be changed, and a folder artists still use can't be removed |
| `qualityprofile`, `metadataprofile` | Read-only; edit them in Zuppa's settings |
| `tag`, `tag/{id}`, `tag/detail` | A tagged indexer is only searched for artists sharing a tag. A tag in use can't be deleted |
| `artist`, `artist/{id}`, `artist/lookup`, `artist/editor` | |
| `album`, `album/{id}`, `album/lookup`, `album/monitor` | |
| `track`, `trackfile`, `mediacover/artist/{id}/…`, `mediacover/album/{id}/…` | Read-only |
| `release` | `GET ?albumId=` searches, `POST` with a `guid` from there sends it to a download client |
| `queue`, `queue/details`, `queue/status`, `queue/{id}`, `queue/bulk` | |
| `history`, `history/artist`, `history/since` | |
| `wanted/missing`, `wanted/cutoff`, `calendar` | |
| `command`, `command/{id}` | `RefreshArtist`, `RefreshAlbum`, `RescanFolders`, `RescanArtist`, `ArtistSearch`, `AlbumSearch`, `MissingAlbumSearch`, `CutoffUnmetAlbumSearch` |
| `indexer`, `indexer/{id}`, `indexer/schema`, `indexer/test` | For Prowlarr; Torznab only, with keys hidden. The test always succeeds |

Anything else answers 404. Refused requests answer 400 with a list of `propertyName` and `errorMessage`; a failing indexer, download client or metadata source answers 503, with details in Zuppa's log.

What differs from Lidarr:

- **Files are never deleted.** `deleteFiles=true` is refused, and taking an item out of the queue leaves what it downloaded on disk.
- **Files are never moved.** `moveFiles=true` is refused. Changing an artist's root folder without it only decides where new downloads go; to move the files too, use **Select** on Zuppa's Artists page, set the monitoring of the artist, pick the folder and tick **Also move the existing files**.
- **Zuppa names artist folders itself**, so only the root folder part of an artist's `path` can change.
- **Removing a root folder** keeps the music, but Zuppa forgets the files in it and any matches you confirmed.
- **Zuppa monitors albums.** An artist counts as monitored while new albums or any of its albums are. Turning it off unmonitors all its albums; turning it on again only monitors new ones (`monitorNewItems`: `all`, `new` means the same).
- **Removing an official album** only unmonitors it, as the next refresh would bring it back.
- **Removing an artist** is refused while one of its downloads is running or waiting for you.
- `MissingAlbumSearch` and `CutoffUnmetAlbumSearch` without an `artistId` do the same: search everything missing or below the upgrade target.
- **Blocklist:** `blocklist=true` on a queue item stops that release from being picked again, but there is no list to read or edit.
- **History** has one event per download, dated when it was added.
- **Releases** have no publish date, and an album has one edition.
- Commands are forgotten when Zuppa restarts.
