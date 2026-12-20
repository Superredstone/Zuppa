# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project

Zuppa: self-hosted music organizer (Lidarr-like). One Rust binary (Axum + Askama + SQLx/Postgres), server-rendered HTML with htmx + Bulma, no frontend build step and no CDNs. README.md holds the full plan: stack, data model, core flows, target repo layout and milestones. Milestones 1 (skeleton, auth, setup wizard), 2 (artists, monitoring, scanner in `src/library.rs`, MusicBrainz client in `src/metadata/`), 3 (lofty tagging, AcoustID matching, rename templates with preview), 4 (review queue) and 5 (fetching: Torznab search and scoring, sending to qBittorrent, Downloads page in `src/downloads.rs` polling torrents tagged `zuppa`) are done. Milestone 6 (auto-import) is done: each grab (`library::send`) gets a `downloads` row and a `zuppa:<id>` qBittorrent tag; `downloads::start` checks every 30s and hardlinks finished, album-tagged files into the library (pinned via `manual_release_group_id`), writes album/album-artist tags (unlinking first so the torrent stays intact), then queues a library scan. With the `search.auto` setting on (off by default), `downloads::search_wanted` runs every 6h and on enabling: monitored, released albums with no files and no live download get their best result with a known audio format sent. qBittorrent and Zuppa must see downloads at the same path. Quality profiles are done: `formats` rows (name, title keywords checked in `position` order, optional `min_mb`/`max_mb` per file, one `fallback` row for unlabeled titles) and `quality_profiles` (ordered `format_ids`); the `search.profile` setting picks the active one, loaded by `settings::active_quality` into a `torznab::Quality` that `torznab::score` uses (returns `Err(reason)` for rejected results). Pages at `/settings/formats` and `/settings/quality` in `src/settings.rs`. Upgrades are done: the scanner stores `bitrate`/`bit_depth` per file, `Quality::file_format` maps them to a format, `quality_profiles.upgrade_until` sets the target; `search_wanted` also searches albums whose worst file ranks below it, and an import into an album that already has files is staged in `<library>/.zuppa-upgrades/<download id>/` (state `upgrade`, `staged`/`targets` columns) until Replace or Discard on the Downloads page. Notifications are done: `src/notify/` (`notify::send(db, event, title, body)` fans out in the background to enabled `notifications` rows subscribed to the event; events `grabbed`, `imported`, `upgrade`, `attention`). A new kind = a file with `KIND` (its form fields, stored as JSON in `config`) and `send`, plus an entry in `KINDS` and an arm in `Target::deliver`; no migration. Media servers (Jellyfin, Plex, Navidrome) are kinds with `group: Group::Media` on `/settings/media-servers`; `notify::library_changed` (called after import, upgrade Replace and rename apply) sends them one rescan 30s after the last change. Logs are done: `src/logs.rs` is a tracing layer that queues `zuppa::*` info and any non-sqlx warning/error on a channel; `logs::start` batch-inserts them into `logs` and prunes rows older than the `logs.days` setting (default 14) daily; page at `/logs`. Later milestones follow the README.

## Commands

```bash
docker compose up -d --build      # full stack, app on http://localhost:8080
docker compose -f docker-compose.yml -f docker-compose.dev.yml up --build   # dev: auto-rebuild on src/templates change
cargo build
cargo clippy
cargo test                        # unit tests in src/; single test: cargo test <name>
DATABASE_URL=postgres://zuppa:zuppa@localhost/zuppa cargo run
```

Compose does not publish the Postgres port; for `cargo run` against it, expose `5432` or run your own Postgres. Env: `DATABASE_URL` (required), `BIND` (default `0.0.0.0:8080`), `RUST_LOG`, optional `TORZNAB_URL`/`TORZNAB_API_KEY` and `QBITTORRENT_URL`/`_USERNAME`/`_PASSWORD` and `SLSKD_URL`/`_USERNAME`/`_PASSWORD` (TORZNAB_* add or update an indexer named `Indexer` at startup, QBITTORRENT_*/SLSKD_* add or update a download client named `qBittorrent`/`slskd`; dev compose sets them for its own Prowlarr on :9696 and qBittorrent on :8090, both configured by init jobs in `dev/`, and slskd on :5030; logins admin / zuppadev; slskd needs `SLSK_USERNAME`/`SLSK_PASSWORD` in the shell or `.env` to reach Soulseek). Migrations in `migrations/` run automatically at startup (`sqlx::migrate!`); add new ones as `NNNN_name.sql`.

## Architecture

- `src/main.rs`: `AppState { db: PgPool }`, router, `render()` (Askama template → HTML response) and `AppError` (any `Into<anyhow::Error>` → logged 500). Handlers return `Result<Response, AppError>` and use `?` freely.
- Each module exposes `routes() -> Router<AppState>`, merged in `main`.
- Auth (`src/auth.rs`): argon2 passwords, session token (UUID) in the `zuppa_session` cookie, rows in `sessions`. Taking `auth::User` as a handler argument makes the route require login (the extractor redirects to `/login`). Every page template has a `user: Option<User>` field used by `templates/base.html`.
- Setup wizard: step 1 (`/setup`, admin account) lives in `auth.rs`; later steps in `src/setup.rs` (`/setup/clients`: add, edit, test and remove download clients; `/setup/indexers`: the same for Torznab indexers, rows in `indexers` (`torznab::IndexerRow`), each Prowlarr feed with its own ticked Prowlarr indexers in `ids`; album search queries every enabled indexer and slskd client).
- Settings are key/value rows in the `settings` table (keys like `qbittorrent.url`); only infra config comes from env vars.
- `src/sources/`: `mod.rs` has `ClientRow` (a `download_clients` row: kind, name, url, credentials, enabled) and the `Client` enum it connects to; a new kind (e.g. slskd) = migration CHECK + `KINDS` + a match arm per method. `qbittorrent.rs` is a small `reqwest` client (`Qbit`) for the Web API v2. `slskd.rs` (Soulseek via slskd API v0): album search also queries every enabled slskd, one result per user folder with link `slskd:<client>:<len>:<user><folder>`; sending browses that folder and enqueues its audio files; its transfers are grouped per folder into `Torrent` items (qBittorrent state names) matched to `downloads.link`, imported from `<slskd downloads dir>/<folder name>`. Grabs go to the first enabled client that takes torrents (falling back to the next); `downloads.client_id` records which one; Downloads and the import loop poll all enabled clients.
- SQL uses runtime `sqlx::query`/`query_as`/`query_scalar` with `.bind()`, not the compile-time macros (no DB needed to build).

## Conventions

- Conventional Commits: `type(scope): summary`; types `feat`, `fix`, `docs`, `refactor`, `test`, `chore`, `build`, `ci`.
- Frontend assets are vendored in `static/` (Bulma, Font Awesome solid, htmx), served at `/static` from the working directory; never link a CDN.
- Frontend/template work: Bulma 1.x classes only (no custom CSS beyond the small `<style>` in `templates/base.html`), Font Awesome icons in `<span class="icon">`. Dark mode is `data-theme` on `<html>`.
- Never touch user library files without a preview/confirmation step (README rule); prefer hardlinks over moves so torrents keep seeding.
