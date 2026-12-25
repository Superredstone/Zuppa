<div align="center">

<img src="static/zuppa.svg" alt="Zuppa logo" width="128">

# Zuppa

**Self-hosted music organizer, like Lidarr but better.**

Find music, download it through torrents (qBittorrent), Soulseek (slskd) or YouTube Music (yt-dlp), then sort, rename and tag your library: automatically, or with your help when a match is uncertain.

[![Build](https://github.com/Superredstone/Zuppa/actions/workflows/container.yml/badge.svg?branch=main)](https://github.com/Superredstone/Zuppa/actions/workflows/container.yml)
![Rust](https://img.shields.io/badge/Rust-Axum-orange?logo=rust)
![Postgres](https://img.shields.io/badge/PostgreSQL-17-336791?logo=postgresql&logoColor=white)
![htmx](https://img.shields.io/badge/htmx-Bulma-3366cc)
![Docker](https://img.shields.io/badge/Docker-Compose-2496ED?logo=docker&logoColor=white)

</div>

---

## ✨ Features

- 🎤 **Artists** from SkyHook (Lidarr's metadata server) or MusicBrainz, with per-album monitoring
- ➕ **Custom artists, albums, singles and songs** for releases MusicBrainz doesn't list yet; an album becomes the official one once it does, and you can link an artist to its official entry
- 🔎 **Search** any number of Torznab indexers (Prowlarr/Jackett, each Prowlarr with its own picked sources), Soulseek via slskd and YouTube Music via yt-dlp
- ⬇️ **Download** through any number of clients (qBittorrent, slskd, yt-dlp), with a live Downloads page
- 🧬 **Auto-import**: match by tags → rename → hardlink (keeps seeding) → fix album tags, with cover art saved in the album folder
- 🆔 **AcoustID fingerprints** identify library files with bad or missing tags
- 🧐 **Review queue** for low-confidence matches
- ✏️ **Rename templates** with live preview; dry-run before any file change
- 🔖 **Tags** on artists and indexers: a tagged indexer is only searched for artists sharing a tag
- 🏷️ **Fix tags** of a song, an album or the whole library: see every change, edit it, and accept song by song
- ⏱️ **Automatic search** for wanted albums (optional, off by default)
- 📅 **Release calendar** for monitored albums, with an iCal feed
- 💡 **Artist suggestions** similar to the ones you monitor, or to a single one, from Deezer (optional, off by default), and the **top songs** of an artist with the album to monitor for each
- 🤖 **MCP server** so AI assistants can browse, add, download and import music and look after the library ([details](#-mcp))
- 🔌 **REST API** with versions and its own keys, for scripts and dashboards ([reference](docs/APIs.md))
- 📚 **Scan and fix** an existing library; files dropped into it are picked up automatically

## 🚀 Quick start

```bash
docker compose up -d --build
```

Open <http://localhost:8080> and follow the setup wizard (admin account, music folders, then download clients and indexers).

> [!IMPORTANT]
> Download clients must see finished files at the **same path** Zuppa does, and downloads and library must share one filesystem so hardlinks work. Zuppa adds torrents to the `zuppa` category in qBittorrent; if you give that category its own save path with Automatic Torrent Management on, keep it on that shared path.
> Zuppa runs as `PUID`/`PGID` (default `1000:1000`, set them in `.env`): use the same user as your download client, and make it own `./data` (`sudo chown -R 1000:1000 data`).

## 📦 Deployment

Prebuilt images are on [GitHub Packages](https://github.com/Superredstone/Zuppa/pkgs/container/zuppa): `ghcr.io/superredstone/zuppa:nightly` (built on every push to `main`) or `ghcr.io/superredstone/zuppa:latest` (last release).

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

Torrents go to the first enabled qBittorrent that accepts them, Soulseek results to the slskd that found them, and Zuppa downloads YouTube results itself. Finished downloads tagged as the album are hardlinked into the library under the rename template; the rest wait on the Downloads page for **Import anyway**.

Torrents you added to qBittorrent yourself can be imported too: **Downloads → Import from qBittorrent**, pick the torrent, then the album (its artist must already be in Zuppa).

### YouTube Music

Add a **yt-dlp (YouTube Music)** client under **Settings > Download clients**; it needs no address or login, and Zuppa's image has everything it uses. Then, on an album's page:

- **Search** lists matching YouTube Music albums, as AAC (about 128 kbps).
- **Add from link** downloads one song or a whole album from a pasted YouTube or YouTube Music link. You see what the link is before it downloads. A song joins the album's other files; if the album already has that song, or a whole album would replace files, it waits for you on the Downloads page.

Automatic search only picks YouTube for artists whose quality profile allows AAC, which the default profile doesn't. Downloads run one at a time.

> [!NOTE]
> Changes at YouTube regularly break yt-dlp; a newer Zuppa image fixes that. YouTube also sometimes blocks servers or heavy use. Check that its terms and your local law allow downloading.

### Uploads

Music on your own device goes in through **Upload**: drop songs or whole album folders, check the album suggested for each group, and add them. If the album already has files, you choose between adding to them and replacing them, which waits for your confirmation on the Downloads page. Behind a reverse proxy, raise its upload limit (nginx: `client_max_body_size`), as it applies to each song, and set `TRUST_PROXY=true` in Zuppa's environment so the addresses it shows start with `https://` (the proxy must send `X-Forwarded-Proto` and pass on the `Host` header).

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

## 🏗️ Architecture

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

## 🗄️ Data model (core tables)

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

## 🔄 Core flows

1. **Add artist** → search the metadata source → pick artist → choose albums to monitor. Not listed yet? Add the artist, album or songs by hand.
2. **Search** → query Torznab indexers, slskd and YouTube Music → score results (format, seeders, size, title match) → send the best to a download client.
3. **Import** → a check every 30s sees the finished download → files tagged as the album are **hardlinked** into the library under the rename template (keeps seeding) and get their album tags fixed; the rest wait for **Import anyway**.
4. **Existing library** → scan → match by MusicBrainz ID, AcoustID fingerprint, or artist and album name. Low-confidence matches wait in the review queue; renames and tag changes are shown before writing. Never touch user files without asking.
5. **Refresh** (daily) → new albums and updated details come in. A custom album with the same artist, title and type as a newly listed one becomes that album and keeps its files, downloads, monitoring and uploaded cover. A custom artist is linked by hand, from its Edit dialog: its albums move to the official artist, and those with the same title, type and year become one.

## 🖥️ UI pages (htmx partials)

Home · Artists · Artist detail (album monitor toggles) · Album detail (tracklist, search, add from link) · Wanted (missing, upgrades, incomplete) · Calendar · Suggestions (similar artists) · Library · **Review queue** · Rename · Retag · Downloads (live status via `hx-trigger="every 3s"`) · Settings (paths, rename template, download clients, indexers, formats, quality profiles, notifications, media servers, API keys, MCP access) · Logs.

## 🔌 API

Scripts, dashboards and other programs can use Zuppa through its REST API at `/api/zuppa/v1`. Create a key under **Settings → API keys**, then:

```bash
curl -H "Authorization: Bearer <key>" http://<host>:8080/api/zuppa/v1/wanted
```

Keys can expire or be read-only, and are separate from MCP tokens. **[docs/APIs.md](docs/APIs.md)** documents every endpoint, the errors and how versions work, along with Zuppa's other interfaces.

## 🤖 MCP

Zuppa has a built-in [MCP](https://modelcontextprotocol.io) server, so AI assistants can look after your music for you: "what am I missing?", "add this artist and get the latest album", "why did that download fail?".

### Connect an assistant

1. Create a token under **Settings → MCP access**. It is shown only once. You can give it an expiry date or make it read-only, and removing it cuts off access at once.
2. Point your assistant at `http://<host>:8080/mcp` (Streamable HTTP) with the header `Authorization: Bearer <token>`.

With Claude Code:

```bash
claude mcp add --transport http zuppa http://<host>:8080/mcp --header "Authorization: Bearer <token>"
```

With clients that use a JSON config (the exact format varies):

```json
{
  "mcpServers": {
    "zuppa": {
      "type": "http",
      "url": "http://<host>:8080/mcp",
      "headers": { "Authorization": "Bearer <token>" }
    }
  }
}
```

Treat a token like a password, and use HTTPS (e.g. a reverse proxy) outside your home network.

### Tools

🔍 = changes nothing, so read-only tokens can use it too. Any other token can use every tool.

**Look things up**

| Tool | What it does |
|---|---|
| 🔍 `list_artists`, `list_albums`, `list_songs` | Browse artists, their albums and tracklists |
| 🔍 `list_root_folders`, `list_quality_profiles`, `list_metadata_profiles` | The music folders and profiles an artist can have |
| 🔍 `list_files` | An album's files: path, size, quality, track and how sure the match is |
| 🔍 `wanted` | Monitored albums that are missing, incomplete or below the quality target, and why |
| 🔍 `downloads` | Recent downloads with import state and live progress; takes the Downloads page's filters, like `status:stalled size:>1gb` |
| 🔍 `calendar` | Upcoming releases of monitored albums |
| 🔍 `logs` | Zuppa's log, by level or text |

**Add and monitor music**

| Tool | What it does |
|---|---|
| 🔍 `find_official_artist`, `find_official_album` | Search the online music database |
| `add_official_artist`, `add_official_album` | Add an artist with its albums, or monitor one album (adding its artist if needed) |
| `monitor_artist`, `monitor_album` | Choose which albums are monitored, and an artist's root folder and profiles |
| `refresh_artist` | Fetch an artist's album list again; albums no longer listed go, unless they have files or downloads |

**Search and download**

| Tool | What it does |
|---|---|
| `search_album` | Search for one album now and download the best result |
| `search_wanted` | Do that for every wanted album, in the background |
| 🔍 `list_releases` | An album's search results, best first, and why Zuppa would reject some |
| `grab_release` | Download one of those results |
| `retry_download` | Give up on a download, skip that release and search for another; its files stay on disk |

**Import**

| Tool | What it does |
|---|---|
| 🔍 `preview_import` | Where each file of a finished download would go, and its tag changes |
| `import_download` | Import exactly what the preview showed; refused if anything changed since |
| 🔍 `list_external` | Torrents in qBittorrent that were added outside Zuppa |
| 🔍 `suggest_external` | Albums such a torrent looks like |
| `track_external` | Make such a torrent Zuppa's download of an album |

**Look after the library**

| Tool | What it does |
|---|---|
| `scan_library` | Read the music folder again |
| 🔍 `list_review` | Files whose album is unsure |
| `decide_review` | Accept such a file as an album's, or skip it for good |
| 🔍 `preview_rename` | What the Rename page would change |
| 🔍 `list_covers`, `list_photos` | Album covers and artist photos found online |
| `set_cover`, `set_photo` | Use one of them |

**Custom items**, for music the online database doesn't list

| Tool | What it does |
|---|---|
| `add_custom_artist`, `add_custom_album`, `add_custom_song` | Add by hand; albums and songs can also go under official artists and albums |
| `edit_custom_artist`, `edit_custom_album`, `edit_custom_song` | Change custom items |
| `remove_custom_artist`, `remove_custom_album`, `remove_custom_song` | Remove custom items; files stay on disk |
| `link_custom_artist` | Merge a custom artist into its official entry |

### Good to know

- **Downloads can start by themselves.** With automatic search on, albums an assistant monitors are searched for and downloaded like any others.
- **Your files are safe.** No tool deletes music files or replaces them. If an album already has files, an import waits until you choose Replace or Discard on the Downloads page.
- **Some things can't be undone:** linking or removing custom items, and replacing a cover or photo you uploaded. Zuppa tells assistants to ask you before linking, importing or changing an image, but can't check that they do, so keep your assistant's own confirmations on.
- **Some removals are refused:** a custom artist that still has albums, and a custom album with an unfinished download.
- **Images** can only be picked from the ones found online, and are changed in Zuppa itself. Existing image files in your music folders are only replaced if you turned that on in Settings.
- **Release ids** from `list_releases` stop working after a restart; list the releases again.

**Only on the web pages:** applying renames, replacing or discarding upgrades, removing official artists and albums, deleting files, uploading music and images, and all settings, logins and tokens.

## 💡 Design notes

- **Hardlinks instead of moves** by default so torrents keep seeding. Needs downloads and library on the same filesystem: document a single `/data` mount.
- **Dry-run/preview for every rename or tag write.**
- **Rename template language**, e.g. `{artist}/{album} ({year})/{medium}/{artist} - {album} - {track} - {title}`, with live preview on the Rename page.
- **Quality profiles**: editable formats (title keywords, MB-per-file size limits) ranked per profile; each artist has one, which drives its searches. Metadata profiles say which release types it can monitor. Upgrades search again until an album reaches the profile's target format; each one waits for confirmation.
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
  docs/            # API reference
  Dockerfile       # multi-stage: rust:slim build → debian:slim + chromaprint-tools, yt-dlp
  docker-compose.yml  # zuppa, postgres, (qbittorrent, slskd, prowlarr for dev)
```

Config from env vars (`DATABASE_URL`, `LIBRARY_PATH`, ...); everything else in the DB settings table, edited from the UI.

### Themes

Pick or make a theme under **Settings > Appearance**. Your own themes are JSON files in `/data/themes` (set `THEMES_PATH` to change it); copy one there to add it, no restart needed. `light` and `dark` each need these 8 colors, as `#rrggbb` (`link` is the secondary color):

```json
{
  "name": "My theme",
  "light": { "background": "#eff1f5", "text": "#4c4f69", "primary": "#8839ef", "link": "#1e66f5", "info": "#04a5e5", "success": "#40a02b", "warning": "#df8e1d", "danger": "#d20f39" },
  "dark": { "background": "#1e1e2e", "text": "#cdd6f4", "primary": "#cba6f7", "link": "#89b4fa", "info": "#89dceb", "success": "#a6e3a1", "warning": "#f9e2af", "danger": "#f38ba8" }
}
```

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
- [x] **Manual upload:** songs and album folders from the browser, grouped by their tags, each group added to the album you confirm.
- [x] **Release calendar:** monitored albums by month, plus an iCal feed.
- [x] **Suggestions:** artists similar to the monitored ones, those most of them point to first; new sources plug in as one file.
- [x] **MCP server:** AI assistants can read the library, add official artists and albums, set monitoring, search for albums, pick releases, retry and import downloads, take over external torrents, settle the review queue, pick covers and artist photos, and add, edit, link and remove custom items, with tokens that can expire or be read-only.
- [x] **YouTube Music:** album search and downloads through yt-dlp, and one song or a whole album from a pasted link.
- [x] **Retag:** tags suggested from the album's tracklist for a song, an album or the library, written only for the songs you accept.

Milestones 2–4 already make Zuppa useful as a tagger/organizer without downloading.

## 📝 Notes

> [!NOTE]
> The legal risk of downloading music is the user's responsibility.

## 🧠 AI disclosure

Zuppa was vibecoded: AI wrote the code. It was directed by a developer who has been programming since 2019, so the decisions behind it are made consciously, knowing how a web application should be written.

## 🤝 Contributing

Commit messages follow [Conventional Commits](https://www.conventionalcommits.org/): `type(scope): summary`, e.g. `feat(auth): add login`, `fix(importer): keep seeding files`. Types: `feat`, `fix`, `docs`, `refactor`, `test`, `chore`, `build`, `ci`.

### AI disclosure

You can use AI tools to contribute, but say so in the pull request. Whatever the AI outputs is your full responsibility as the contributor, as if you had written it yourself.

## 📄 License

Zuppa is free software under the [GNU General Public License](LICENSE), version 3 or (at your option) any later version. The bundled files in `static/css`, `static/js` and `static/webfonts` (Bulma, Font Awesome, htmx) keep their own licenses.
