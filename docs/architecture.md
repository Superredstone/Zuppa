# Architecture

## Overview

```
Browser ──htmx──▶ Axum (HTML handlers; JSON-RPC at /mcp; REST at /api/zuppa/v1)
                     │
                     ├── Postgres (library, downloads, jobs, settings)
                     └── Worker tasks (same binary, tokio)
                          ├── Indexer search (Torznab)
                          ├── qBittorrent / slskd / yt-dlp: add/poll
                          ├── Importer: match by tags → rename → hardlink → fix album tags
                          └── Library scanner (on demand, after imports, and on file changes via notify): tags → fingerprint → match
```

One binary and one container, plus Postgres. Workers run as tokio tasks; no microservices.

## Stack

| Layer | Pick | Why |
|---|---|---|
| Web framework | **Axum** (Tokio) | Most widely used async Rust framework, tower middleware, fits server-rendered HTML |
| Templates | **Askama** | Compile-time checked templates; partials work well with htmx |
| DB access | **SQLx** + migrations | Plain SQL checked at runtime (no database needed to build), no ORM |
| Background jobs | Postgres queue (`FOR UPDATE SKIP LOCKED`) | No Redis; one jobs table |
| Tagging | **lofty** | ID3, Vorbis, FLAC, MP4, Opus |
| Metadata | **SkyHook**, Lidarr's metadata server (default), or **MusicBrainz**, + Cover Art Archive | Same data Lidarr uses |
| Fingerprinting | **AcoustID** via `fpcalc` (Chromaprint) | Identifies files with bad or missing tags |
| qBittorrent | `reqwest` against Web API v2 | ~6 endpoints, no client crate needed |
| slskd | `reqwest` against API v0 | Soulseek search, enqueue, transfer polling |
| YouTube Music | the `yt-dlp` program, with Deno and ffmpeg | Album search and downloads; follows YouTube's changes |
| Indexers | **Torznab** via Prowlarr/Jackett | One protocol, many trackers |
| File watching | `notify` | Rescans the library when files are added, removed or renamed |
| Auth | `argon2` + session cookie, sessions in Postgres | Login even when self-hosted |
| Frontend | htmx + Bulma, no build step | Static files served by Axum |
| Database | PostgreSQL | |
| Deployment | Docker / Docker Compose | |

## Data model (core tables)

- `artists`, `release_groups` (albums, EPs and singles) and `tracks`: MusicBrainz IDs + monitoring; `custom` marks rows added by hand, which get a random ID
- `root_folders`: the music folders, with what artists added to each start with; each artist's new files go to its own
- `files`: path, format, bitrate, tags, fingerprint, matched `release_group_id` and `match_confidence`
- `downloads`: what was sent to which client for which album, and its state
- `download_clients`, `indexers`, `formats`, `quality_profiles`, `metadata_profiles`, `notifications`, `mcp_tokens`: what you set up in the UI
- `similar_artists`: what each source of similar artists answered for a monitored artist; `hidden_suggestions` are the ones you don't want
- `images`: cached and uploaded covers and artist photos
- `jobs`: background work such as library scans
- `logs`, `settings`, `users`, `sessions`

Wanted albums and the review queue are not tables: they are queries over monitored albums and low-confidence files.

## Core flows

1. **Add artist** → search the metadata source → pick artist → choose albums to monitor. Not listed yet? Add the artist, album or songs by hand.
2. **Search** → query Torznab indexers, slskd and YouTube Music → score results (format, seeders, size, title match) → send the best to a download client.
3. **Import** → a check every 30s sees the finished download → files tagged as the album are **hardlinked** into the library under the rename template (keeps seeding) and get their album tags fixed; the rest wait for **Import anyway**.
4. **Existing library** → scan → match by MusicBrainz ID, AcoustID fingerprint, or artist and album name. Low-confidence matches wait in the review queue; renames and tag changes are shown before writing. Never touch user files without asking.
5. **Refresh** (daily) → new albums and updated details come in. A custom album with the same artist, title and type as a newly listed one becomes that album and keeps its files, downloads, monitoring and uploaded cover. A custom artist is linked by hand, from its Edit dialog: its albums move to the official artist, and those with the same title, type and year become one.

## UI pages (htmx partials)

Home (needs attention, active downloads, recent imports, upcoming releases, counters) · Artists · Artist detail (album monitor toggles) · Album detail (tracklist, search, add from link) · Wanted (missing, upgrades, incomplete) · Calendar · Suggestions (similar artists) · Library · **Review queue** · Rename · Retag · Downloads (live status via `hx-trigger="every 3s"`) · Settings (paths, rename template, download clients, indexers, formats, quality profiles, notifications, media servers, API keys, MCP access) · Logs.

## Design notes

- **Hardlinks instead of moves** by default so torrents keep seeding. Needs downloads and library on the same filesystem: document a single `/data` mount.
- **Dry-run/preview for every rename or tag write.**
- **Rename template language**, e.g. `{artist}/{album} ({year})/{medium}/{artist} - {album} - {track} - {title}`, with live preview on the Rename page.
- **Quality profiles**: editable formats (title keywords, MB-per-file size limits) ranked per profile; each artist has one, which drives its searches. Metadata profiles say which release types it can monitor. Upgrades search again until an album reaches the profile's target format; each one waits for confirmation.
- **Download clients** are rows in `download_clients` (kind, URL, credentials) behind a `Client` enum in `src/sources/mod.rs`; a new kind adds a variant.
- **Respect MusicBrainz rate limits** (1 req/s, proper User-Agent). Cache responses in Postgres; optional self-hosted MB mirror later.
- **Healthcheck endpoint** + docker compose healthchecks.
- **Prometheus `/metrics`** (optional, later).

## Repo layout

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
    from_link.rs   # one song or an album from a YouTube link
    upload.rs      # music uploaded from the browser
    tags.rs        # tags of artists and indexers
    theme.rs themes/  # appearance settings, built-in themes
    wanted.rs calendar.rs suggestions.rs logs.rs  # their pages
    mcp.rs rest.rs # MCP server; REST API running the same tools
    api/           # Lidarr's API, for Prowlarr and other Lidarr programs
    jobs.rs watch.rs version.rs    # job queue, file watcher, update check
    sources/       # torznab, qbittorrent, slskd, ytdlp
    metadata/      # skyhook, musicbrainz, acoustid
    similar/       # sources of similar artists: deezer
    notify/        # ntfy, Discord, email, webhook, media servers
  templates/       # askama pages and htmx partials
  static/          # vendored htmx, Bulma, Font Awesome (no CDNs)
  docs/            # guides and API reference
  Dockerfile       # multi-stage: rust:slim build → debian:slim + chromaprint-tools, yt-dlp
  docker-compose.yml  # zuppa, postgres, (qbittorrent, slskd, prowlarr for dev)
```

Config from env vars (`DATABASE_URL`, `LIBRARY_PATH`, ...); everything else in the DB settings table, edited from the UI.
