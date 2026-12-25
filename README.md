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
- 🤖 **MCP server** so AI assistants can browse, add, download and import music and look after the library ([details](docs/mcp.md))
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

To run a prebuilt image instead, see [Deployment](docs/deployment.md).

## 📖 Documentation

| Page | What's in it |
|---|---|
| [Deployment](docs/deployment.md) | Prebuilt images, compose file, updates, reverse proxy |
| [Using Zuppa](docs/usage.md) | Downloads and imports, YouTube Music, uploads, themes |
| [MCP](docs/mcp.md) | Connect an AI assistant, and the tools it gets |
| [APIs](docs/APIs.md) | REST API reference, and the Lidarr-compatible API |
| [Architecture](docs/architecture.md) | Stack, data model, core flows, design notes, repo layout |
| [Milestones](docs/milestones.md) | What is done |
| [Contributing](docs/CONTRIBUTING.md) | Development setup, commit messages, use of AI |

## 📝 Notes

> [!NOTE]
> The legal risk of downloading music is the user's responsibility.

## 🧠 AI disclosure

Zuppa was vibecoded: AI wrote the code. It was directed by a developer who has been programming since 2019, so the decisions behind it are made consciously, knowing how a web application should be written.

## 📄 License

Zuppa is free software under the [GNU General Public License](LICENSE), version 3 or (at your option) any later version. The bundled files in `static/css`, `static/js` and `static/webfonts` (Bulma, Font Awesome, htmx) keep their own licenses.
