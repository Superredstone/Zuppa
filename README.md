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

- 🎤 **Artists** from MusicBrainz, with per-album monitoring
- 🔎 **Search** any number of Torznab indexers (Prowlarr/Jackett, each Prowlarr with its own picked sources) and Soulseek via slskd
- ⬇️ **Download** through any number of clients (qBittorrent, slskd), with a live Downloads page
- 🧬 **Auto-import**: AcoustID fingerprint → MusicBrainz match → tag → rename → hardlink (keeps seeding), with cover art saved in the album folder
- 🧐 **Review queue** for low-confidence matches
- ✏️ **Rename templates** with live preview; dry-run before any file change
- ⏱️ **Automatic search** for wanted albums (optional, off by default)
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
      DATA_DIR: /data
    volumes:
      - /path/to/data:/data
    ports: ["8080:8080"]
  db:
    image: postgres:17
    environment:
      POSTGRES_USER: zuppa
      POSTGRES_PASSWORD: zuppa
```

Torrents go to the first enabled qBittorrent that accepts them, Soulseek results to the slskd that found them. Finished downloads tagged as the album are hardlinked into the library under the rename template; the rest wait on the Downloads page for **Import anyway**.

## 🛠️ Development

```bash
docker compose -f docker-compose.yml -f docker-compose.dev.yml up --build
```

Also starts Prowlarr (`:9696`), qBittorrent (`:8090`) and slskd (`:5030`); logins `admin` / `zuppadev`. slskd needs a Soulseek account: set `SLSK_USERNAME` and `SLSK_PASSWORD` in your shell or `.env`.

## 🧱 Stack

| Layer | Pick | Why |
|---|---|---|
| Web framework | **Axum** (Tokio) | Most widely used async Rust framework, tower middleware, fits server-rendered HTML |
| Templates | **Askama** | Compile-time checked templates; partials work well with htmx |
| DB access | **SQLx** + migrations | Compile-time checked SQL, no ORM |
| Background jobs | Postgres queue (`FOR UPDATE SKIP LOCKED`) | No Redis; one jobs table |
| Tagging | **lofty** | ID3, Vorbis, FLAC, MP4, Opus |
| Metadata | **MusicBrainz** + Cover Art Archive | Same source Lidarr uses |
| Fingerprinting | **AcoustID** via `fpcalc` (Chromaprint) | Identifies files with bad or missing tags |
| qBittorrent | `reqwest` against Web API v2 | ~6 endpoints, no client crate needed |
| slskd | `reqwest` against API v0 | Soulseek search, enqueue, transfer polling |
| Indexers | **Torznab** via Prowlarr/Jackett | One protocol, many trackers |
| File watching | `notify` | Rescans the library when files are added, removed or renamed |
| Auth | `argon2` + `tower-sessions` (Postgres store) | Login even when self-hosted |
| Frontend | htmx + Bulma, no build step | Static files served by Axum |
| Database | PostgreSQL | |
| Deployment | Docker / Docker Compose | |

## 🏗️ Architecture

```
Browser ──htmx──▶ Axum (HTML handlers)
                     │
                     ├── Postgres (library, wanted, jobs, settings)
                     └── Worker tasks (same binary, tokio)
                          ├── Indexer search (Torznab)
                          ├── qBittorrent / slskd: add/poll
                          ├── Importer: fingerprint → match → tag → rename → hardlink/move
                          └── Library scanner (on demand, after imports, and on file changes via notify)
```

One binary and one container, plus Postgres. Workers run as tokio tasks; no microservices.

## 🗄️ Data model (core tables)

- `artists`, `release_groups`, `releases`, `tracks`: MusicBrainz IDs + local status
- `files`: path, format, bitrate, fingerprint, `track_id` (nullable), `match_confidence`
- `wanted`: what to fetch, with a quality profile
- `downloads`: torrent hash, qBit state, linked `wanted` row
- `jobs`: type, payload (jsonb), state, attempts, `run_at`
- `review_queue`: imports below the confidence threshold, waiting for the user
- `settings`, `users`

## 🔄 Core flows

1. **Add artist** → search MusicBrainz → pick artist → choose albums to monitor → rows go into `wanted`.
2. **Search** → query Torznab → score results (format, seeders, size, title match) → send best to qBit with category `zuppa`.
3. **Download done** → poll job sees completion → enqueue import job.
4. **Import** → read existing tags → AcoustID fingerprint → match MusicBrainz release → confidence score:
   - **High:** write tags, add cover art, rename via template, **hardlink** into library (keeps seeding).
   - **Low:** add to `review_queue`; UI shows candidate matches side by side and the user picks one.
5. **Existing library** → scan, match the same way, show proposed changes before writing. Never touch user files without asking.

## 🖥️ UI pages (htmx partials)

Dashboard · Artists · Artist detail (album monitor toggles) · Wanted · Downloads (live status via `hx-trigger="every 3s"`) · **Review queue** · Settings (paths, download clients, indexers (System → Indexers), rename template, quality) · Logs.

## 💡 Design notes

- **Hardlinks instead of moves** by default so torrents keep seeding. Needs downloads and library on the same filesystem: document a single `/data` mount.
- **Dry-run/preview for every rename or tag write.**
- **Rename template language**, e.g. `{albumartist}/{year} - {album}/{disc}{track:02} {title}`, with live preview in settings.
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
    web/           # handlers per page
    db/            # queries
    jobs/          # queue + workers
    sources/       # torznab, qbittorrent, slskd
    metadata/      # musicbrainz, acoustid
    library/       # tagging, renaming, scanning
  templates/       # askama, partials/
  static/          # vendored htmx, Bulma, Font Awesome (no CDNs)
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
- [x] **Notifications:** any number of ntfy, Discord and webhook targets, each with its own events; new kinds plug in as one file.
- [x] **Media-server hooks:** Jellyfin/Emby, Plex and Navidrome/Subsonic rescan after imports, upgrades and renames.
- [x] **Logs page:** info, warnings and errors saved in Postgres, filter and search, kept for a set number of days.
- [x] **Wanted page:** missing albums and upgrades grouped by artist, each with why it is still missing and one-click Find it, Choose and Don't want.
- [x] **Extras:** file watching (`notify`) for manual drops into the library (finished downloads are found by polling the clients every 30s), cover art and artist photos saved into library folders that have none (or always, with a setting).
- [x] **Custom items:** artists, albums, singles and songs added by hand before MusicBrainz lists them; a custom album becomes the official one once a refresh finds it.

Milestones 2–4 already make Zuppa useful as a tagger/organizer without downloading.

## 📝 Notes

> [!NOTE]
> Torrent fetching legal risk is the user's responsibility.

## 🤝 Contributing

Commit messages follow [Conventional Commits](https://www.conventionalcommits.org/): `type(scope): summary`, e.g. `feat(auth): add login`, `fix(importer): keep seeding files`. Types: `feat`, `fix`, `docs`, `refactor`, `test`, `chore`, `build`, `ci`.

## 📄 License

Zuppa is free software under the [GNU General Public License](LICENSE), version 3 or (at your option) any later version. The bundled files in `static/css`, `static/js` and `static/webfonts` (Bulma, Font Awesome, htmx) keep their own licenses.
