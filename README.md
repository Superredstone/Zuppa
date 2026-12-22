<div align="center">

<img src="static/zuppa.svg" alt="Zuppa logo" width="128">

# Zuppa

**Self-hosted music organizer, like Lidarr but better.**

Find music, download it through torrents (qBittorrent) or Soulseek (slskd), then sort, rename and tag your library: automatically, or with your help when a match is uncertain.

![Rust](https://img.shields.io/badge/Rust-Axum-orange?logo=rust)
![Postgres](https://img.shields.io/badge/PostgreSQL-17-336791?logo=postgresql&logoColor=white)
![htmx](https://img.shields.io/badge/htmx-Bulma-3366cc)
![Docker](https://img.shields.io/badge/Docker-Compose-2496ED?logo=docker&logoColor=white)

</div>

---

## ✨ Features

- 🎤 **Artists** from Lidarr's metadata server or MusicBrainz, with per-album monitoring
- ➕ **Custom artists, albums, singles and songs** for releases MusicBrainz doesn't list yet; an album becomes the official one once it does, and you can link an artist to its official entry
- 🔎 **Search** any number of Torznab indexers (Prowlarr/Jackett, each Prowlarr with its own picked sources) and Soulseek via slskd
- ⬇️ **Download** through any number of clients (qBittorrent, slskd), with a live Downloads page
- 🧬 **Auto-import**: match by tags → rename → hardlink (keeps seeding) → fix album tags, with cover art saved in the album folder
- 🆔 **AcoustID fingerprints** identify library files with bad or missing tags
- 🧐 **Review queue** for low-confidence matches
- ✏️ **Rename templates** with live preview; dry-run before any file change
- ⏱️ **Automatic search** for wanted albums (optional, off by default)
- 📅 **Release calendar** for monitored albums, with an iCal feed
- 🤖 **MCP server** so AI assistants can browse, add, monitor, search and download music
- 📚 **Scan and fix** an existing library; files dropped into it are picked up automatically

## 🚀 Quick start

```bash
docker compose up -d --build
```

Open <http://localhost:8080> and follow the setup wizard (admin account, then download clients and indexers).

> [!IMPORTANT]
> Download clients must see finished files at the **same path** Zuppa does, and downloads and library must share one filesystem so hardlinks work. Zuppa adds torrents to the `zuppa` category in qBittorrent; if you give that category its own save path with Automatic Torrent Management on, keep it on that shared path.
> Zuppa runs as `PUID`/`PGID` (default `1000:1000`, set them in `.env`): use the same user as your download client, and make it own `./data` (`sudo chown -R 1000:1000 data`).

## 📦 Deployment

Prebuilt images are on [GitHub Packages](https://github.com/Superredstone/Zuppa/pkgs/container/zuppa): `ghcr.io/superredstone/zuppa:nightly` (built daily from `main`) or `ghcr.io/superredstone/zuppa:latest` (last release).

Mount downloads and library under one `/data` volume:

```yaml
services:
  zuppa:
    image: ghcr.io/superredstone/zuppa:latest
    environment:
      DATABASE_URL: postgres://zuppa:zuppa@db/zuppa
    volumes:
      - /path/to/data:/data
    ports: ["8080:8080"]
  db:
    image: postgres:17
    environment:
      POSTGRES_USER: zuppa
      POSTGRES_PASSWORD: zuppa
    volumes: [db:/var/lib/postgresql/data]
volumes:
  db:
```

> [!WARNING]
> Database migrations run at startup and can't be undone: an older version won't start on a database a newer one has upgraded. Back up Postgres before updating.

Torrents go to the first enabled qBittorrent that accepts them, Soulseek results to the slskd that found them. Finished downloads tagged as the album are hardlinked into the library under the rename template; the rest wait on the Downloads page for **Import anyway**.

Torrents you added to qBittorrent yourself can be imported too: **Downloads → Import from qBittorrent**, pick the torrent, then the album (its artist must already be in Zuppa).

## 🛠️ Development

```bash
docker compose -f docker-compose.yml -f docker-compose.dev.yml up --build
```

Zuppa rebuilds when `src`, `templates` or `migrations` change. Run the tests with `cargo test` (no database needed) and the linter with `cargo clippy`.

Also starts Prowlarr (`:9696`), qBittorrent (`:8090`) and slskd (`:5030`); logins `admin` / `zuppadev`. slskd needs a Soulseek account: set `SLSK_USERNAME` and `SLSK_PASSWORD` in your shell or `.env`.

## 🧱 Stack

| Layer | Pick | Why |
|---|---|---|
| Web framework | **Axum** (Tokio) | Most widely used async Rust framework, tower middleware, fits server-rendered HTML |
| Templates | **Askama** | Compile-time checked templates; partials work well with htmx |
| DB access | **SQLx** + migrations | Plain SQL checked at runtime (no database needed to build), no ORM |
| Background jobs | Postgres queue (`FOR UPDATE SKIP LOCKED`) | No Redis; one jobs table |
| Tagging | **lofty** | ID3, Vorbis, FLAC, MP4, Opus |
| Metadata | **Lidarr's metadata server** (default) or **MusicBrainz**, + Cover Art Archive | Same data Lidarr uses |
| Fingerprinting | **AcoustID** via `fpcalc` (Chromaprint) | Identifies files with bad or missing tags |
| qBittorrent | `reqwest` against Web API v2 | ~6 endpoints, no client crate needed |
| slskd | `reqwest` against API v0 | Soulseek search, enqueue, transfer polling |
| Indexers | **Torznab** via Prowlarr/Jackett | One protocol, many trackers |
| File watching | `notify` | Rescans the library when files are added, removed or renamed |
| Auth | `argon2` + session cookie, sessions in Postgres | Login even when self-hosted |
| Frontend | htmx + Bulma, no build step | Static files served by Axum |
| Database | PostgreSQL | |
| Deployment | Docker / Docker Compose | |

## 🏗️ Architecture

```
Browser ──htmx──▶ Axum (HTML handlers; JSON-RPC at /mcp)
                     │
                     ├── Postgres (library, downloads, jobs, settings)
                     └── Worker tasks (same binary, tokio)
                          ├── Indexer search (Torznab)
                          ├── qBittorrent / slskd: add/poll
                          ├── Importer: match by tags → rename → hardlink → fix album tags
                          └── Library scanner (on demand, after imports, and on file changes via notify): tags → fingerprint → match
```

One binary and one container, plus Postgres. Workers run as tokio tasks; no microservices.

## 🗄️ Data model (core tables)

- `artists`, `release_groups` (albums, EPs and singles) and `tracks`: MusicBrainz IDs + monitoring; `custom` marks rows added by hand, which get a random ID
- `files`: path, format, bitrate, tags, fingerprint, matched `release_group_id` and `match_confidence`
- `downloads`: what was sent to which client for which album, and its state
- `download_clients`, `indexers`, `formats`, `quality_profiles`, `notifications`, `mcp_tokens`: what you set up in the UI
- `images`: cached and uploaded covers and artist photos
- `jobs`: background work such as library scans
- `logs`, `settings`, `users`, `sessions`

Wanted albums and the review queue are not tables: they are queries over monitored albums and low-confidence files.

## 🔄 Core flows

1. **Add artist** → search the metadata source → pick artist → choose albums to monitor. Not listed yet? Add the artist, album or songs by hand.
2. **Search** → query Torznab indexers and slskd → score results (format, seeders, size, title match) → send the best to a download client.
3. **Import** → a check every 30s sees the finished download → files tagged as the album are **hardlinked** into the library under the rename template (keeps seeding) and get their album tags fixed; the rest wait for **Import anyway**.
4. **Existing library** → scan → match by MusicBrainz ID, AcoustID fingerprint, or artist and album name. Low-confidence matches wait in the review queue; renames and tag changes are shown before writing. Never touch user files without asking.
5. **Refresh** (daily) → new albums and updated details come in. A custom album with the same artist, title and type as a newly listed one becomes that album and keeps its files, downloads, monitoring and uploaded cover. A custom artist is linked by hand, from its Edit dialog: its albums move to the official artist, and those with the same title, type and year become one.

## 🖥️ UI pages (htmx partials)

Home · Artists · Artist detail (album monitor toggles) · Album detail (tracklist, search) · Wanted (missing, upgrades, incomplete) · Calendar · Library · **Review queue** · Rename · Downloads (live status via `hx-trigger="every 3s"`) · Settings (paths, rename template, download clients, indexers, formats, quality profiles, notifications, media servers, MCP access) · Logs.

## 🤖 MCP

Create a token under **Settings → MCP access** and point your assistant at `http://<host>:8080/mcp` with `Authorization: Bearer <token>`.

| Tools | What they do |
|---|---|
| `list_artists`, `list_albums`, `list_songs`, `list_files` | Read the library, down to file quality |
| `wanted`, `downloads`, `calendar`, `logs` | See what is missing, downloading, coming up or failing |
| `list_review`, `decide_review` | Settle files whose album is unsure |
| `preview_import`, `import_download` | Check a finished download's files, then import them exactly as shown |
| `list_external`, `suggest_external`, `track_external` | Take over torrents added outside Zuppa |
| `preview_rename` | See what the Rename page would change |
| `scan_library`, `refresh_artist` | Read the music folder or an artist's album list again |
| `find_official_artist`, `find_official_album` | Search the online music database |
| `add_official_artist`, `add_official_album` | Add an artist, or one album with its artist |
| `monitor_artist`, `monitor_album` | Choose what is monitored |
| `search_album` | Search for an album now and download the best result |
| `search_wanted` | Search for every wanted album in the background |
| `list_releases`, `grab_release` | See an album's search results and download a specific one |
| `retry_download` | Give up on a download and search for another release |
| `list_covers`, `set_cover`, `list_photos`, `set_photo` | Pick another cover or artist photo from the ones found online |
| `link_custom_artist` | Merge a custom artist into its official entry |
| `add_custom_artist`, `add_custom_album`, `add_custom_song` | Add what MusicBrainz doesn't list yet |
| `edit_custom_artist`, `edit_custom_album`, `edit_custom_song` | Change custom items |
| `remove_custom_artist`, `remove_custom_album`, `remove_custom_song` | Remove custom items |

A **read-only** token only gets the tools that change nothing (the `list_*`, `find_*`, `preview_*` and `suggest_*` tools, `wanted`, `downloads`, `calendar` and `logs`); any other token can use every tool. None can delete files, and official items can't be edited or removed. An artist that still has albums, or an album with an unfinished download, is not removed.

## 💡 Design notes

- **Hardlinks instead of moves** by default so torrents keep seeding. Needs downloads and library on the same filesystem: document a single `/data` mount.
- **Dry-run/preview for every rename or tag write.**
- **Rename template language**, e.g. `{artist}/{album} ({year})/{medium}/{artist} - {album} - {track} - {title}`, with live preview on the Rename page.
- **Quality profiles**: editable formats (title keywords, MB-per-file size limits) ranked per profile; the active profile drives every search. Upgrades search again until an album reaches the profile's target format; each one waits for confirmation.
- **Download clients** are rows in `download_clients` (kind, URL, credentials) behind a `Client` enum in `src/sources/mod.rs`; a new kind adds a variant.
- **Respect MusicBrainz rate limits** (1 req/s, proper User-Agent). Cache responses in Postgres; optional self-hosted MB mirror later.
- **Healthcheck endpoint** + docker compose healthchecks.
- **Prometheus `/metrics`** (optional, later).

## 📁 Repo layout

```
zuppa/
  Cargo.toml
  migrations/
  src/
    main.rs        # config, router, spawn workers
    auth.rs setup.rs settings.rs   # login, setup wizard, settings pages
    library.rs     # artists, albums, scanning, matching, renaming
    custom.rs      # artists, albums and songs added by hand
    downloads.rs   # automatic search, download polling, import
    external.rs    # import torrents added to qBittorrent outside Zuppa
    wanted.rs calendar.rs logs.rs  # their pages
    mcp.rs api.rs  # MCP server; Lidarr-like API for Prowlarr
    jobs.rs watch.rs version.rs    # job queue, file watcher, update check
    sources/       # torznab, qbittorrent, slskd
    metadata/      # lidarr, musicbrainz, acoustid
    notify/        # ntfy, Discord, email, webhook, media servers
  templates/       # askama pages and htmx partials
  static/          # vendored htmx, Bulma, Font Awesome (no CDNs)
  docs/            # designs and plans
  Dockerfile       # multi-stage: rust:slim build → debian:slim + chromaprint-tools
  docker-compose.yml  # zuppa, postgres, (qbittorrent, slskd, prowlarr for dev)
```

Config from env vars (`DATABASE_URL`, `LIBRARY_PATH`, ...); everything else in the DB settings table, edited from the UI.

## 🗺️ Milestones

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
- [x] **Release calendar:** monitored albums by month, plus an iCal feed.
- [x] **MCP server:** AI assistants can read the library, add official artists and albums, set monitoring, search for albums, pick releases, retry downloads, pick covers and artist photos, and add, edit, link and remove custom items, with tokens that can expire or be read-only.

Milestones 2–4 already make Zuppa useful as a tagger/organizer without downloading.

## 📝 Notes

> [!NOTE]
> Torrent fetching legal risk is the user's responsibility.

## 🤝 Contributing

Commit messages follow [Conventional Commits](https://www.conventionalcommits.org/): `type(scope): summary`, e.g. `feat(auth): add login`, `fix(importer): keep seeding files`. Types: `feat`, `fix`, `docs`, `refactor`, `test`, `chore`, `build`, `ci`.

## 📄 License

Zuppa is free software under the [GNU General Public License](LICENSE), version 3 or (at your option) any later version. The bundled files in `static/css`, `static/js` and `static/webfonts` (Bulma, Font Awesome, htmx) keep their own licenses.
