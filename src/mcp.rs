//! MCP server (Streamable HTTP, JSON responses only, stateless) at `/mcp`, for AI assistants.
//! Clients authenticate with `Authorization: Bearer <token>`; tokens live in `mcp_tokens`, made on `/settings/mcp`.
//! The REST API (`rest.rs`) runs the same tools, with its own keys in the same table (`kind` = api), made on `/settings/api`.
use askama::Template;
use axum::{
    Form, Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::post,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    AppError, AppState,
    auth::{User, base_url},
    calendar,
    custom::{self, AlbumForm, ArtistForm, SongForm},
    downloads, external, library, logs, metadata,
    profiles::Picked,
    render, wanted,
};

const PROTOCOLS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

pub fn routes() -> Router<AppState> {
    Router::new()
        // shortcut: no GET SSE stream (server never pushes); 405 tells clients so, per the spec.
        .route("/mcp", post(rpc).get(|| async { StatusCode::METHOD_NOT_ALLOWED }))
        .merge(key_routes(&MCP))
        .merge(key_routes(&API))
}

// ---- Tokens page ----

/// A kind of access key; one kind never works in place of the other.
pub(crate) struct Keys {
    kind: &'static str,
    path: &'static str,
    prefix: &'static str,
}

pub(crate) const MCP: Keys = Keys { kind: "mcp", path: "/settings/mcp", prefix: "zuppa_" };
pub(crate) const API: Keys = Keys { kind: "api", path: "/settings/api", prefix: "zuppa_api_" };

fn key_routes(keys: &'static Keys) -> Router<AppState> {
    Router::new()
        .route(
            keys.path,
            axum::routing::get(move |user: User, state: State<AppState>, headers: HeaderMap| page(keys, user, state, headers))
                .post(move |user: User, state: State<AppState>, headers: HeaderMap, form: Form<NewToken>| create(keys, user, state, headers, form)),
        )
        .route(&format!("{}/{{id}}/delete", keys.path), post(move |user: User, state: State<AppState>, id: Path<i64>| remove(keys, user, state, id)))
}

fn new_token(keys: &Keys) -> String {
    // Two v4 UUIDs: 244 random bits.
    format!("{}{}{}", keys.prefix, uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

struct TokenView {
    id: i64,
    name: String,
    created: String,
    expires: String,
    expired: bool,
    read_only: bool,
    last_used: String,
}

#[derive(Template)]
#[template(path = "settings_mcp.html")]
struct Page {
    user: Option<User>,
    /// The API keys page rather than the MCP one.
    api: bool,
    path: &'static str,
    url: String,
    today: String,
    tokens: Vec<TokenView>,
    created: Option<String>,
    error: Option<&'static str>,
}

impl Page {
    /// What the page calls its keys.
    fn key(&self) -> &'static str {
        if self.api { "key" } else { "token" }
    }
}

async fn show(keys: &Keys, user: User, s: &AppState, headers: &HeaderMap, created: Option<String>, error: Option<&'static str>) -> Result<Response, AppError> {
    type Row = (i64, String, chrono::DateTime<chrono::Utc>, Option<chrono::DateTime<chrono::Utc>>, Option<chrono::DateTime<chrono::Utc>>, bool);
    let rows: Vec<Row> = sqlx::query_as("SELECT id, name, created_at, expires_at, last_used_at, read_only FROM mcp_tokens WHERE kind = $1 ORDER BY id")
        .bind(keys.kind)
        .fetch_all(&s.db)
        .await?;
    let now = chrono::Utc::now();
    let day = |t: chrono::DateTime<chrono::Utc>| t.format("%Y-%m-%d").to_string();
    let tokens = rows
        .into_iter()
        .map(|(id, name, created, expires, used, read_only)| TokenView {
            id,
            name,
            created: day(created),
            expires: expires.map(day).unwrap_or_else(|| "Never".into()),
            expired: expires.is_some_and(|e| e <= now),
            read_only,
            last_used: used.map(|u| u.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_else(|| "Never".into()),
        })
        .collect();
    let api = keys.kind == API.kind;
    let url = format!("{}{}", base_url(headers), if api { "/api/zuppa/v1" } else { "/mcp" });
    render(Page { user: Some(user), api, path: keys.path, url, today: day(now), tokens, created, error })
}

async fn page(keys: &Keys, user: User, State(s): State<AppState>, headers: HeaderMap) -> Result<Response, AppError> {
    show(keys, user, &s, &headers, None, None).await
}

#[derive(Deserialize)]
struct NewToken {
    name: String,
    #[serde(default)]
    expires: String,
    /// Checkbox: present only when ticked.
    read_only: Option<String>,
}

async fn create(keys: &Keys, user: User, State(s): State<AppState>, headers: HeaderMap, Form(f): Form<NewToken>) -> Result<Response, AppError> {
    let name = f.name.trim();
    let expires = match f.expires.trim() {
        "" => None,
        d => match chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d") {
            Ok(d) if d > chrono::Utc::now().date_naive() => Some(d.and_hms_opt(0, 0, 0).unwrap().and_utc()),
            _ => return show(keys, user, &s, &headers, None, Some("Pick an expiry date after today.")).await,
        },
    };
    if name.is_empty() {
        return show(keys, user, &s, &headers, None, Some("A name is required.")).await;
    }
    let token = new_token(keys);
    sqlx::query("INSERT INTO mcp_tokens (name, token, expires_at, read_only, kind) VALUES ($1, $2, $3, $4, $5)")
        .bind(name)
        .bind(&token)
        .bind(expires)
        .bind(f.read_only.is_some())
        .bind(keys.kind)
        .execute(&s.db)
        .await?;
    tracing::info!("{} {name} created", if keys.kind == API.kind { "API key" } else { "MCP token" });
    show(keys, user, &s, &headers, Some(token), None).await
}

async fn remove(keys: &Keys, _: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    sqlx::query("DELETE FROM mcp_tokens WHERE id = $1 AND kind = $2").bind(id).bind(keys.kind).execute(&s.db).await?;
    Ok(Redirect::to(keys.path).into_response())
}

// ---- JSON-RPC endpoint ----

/// Whether the bearer token is read-only, or None if there is no such key of this kind or it has expired; records its use.
pub(crate) async fn authorized(s: &AppState, headers: &HeaderMap, keys: &Keys) -> sqlx::Result<Option<bool>> {
    let Some(token) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")).filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    sqlx::query_scalar(
        "UPDATE mcp_tokens SET last_used_at = now() WHERE token = $1 AND kind = $2 AND (expires_at IS NULL OR expires_at > now()) RETURNING read_only",
    )
    .bind(token.trim())
    .bind(keys.kind)
    .fetch_optional(&s.db)
    .await
}

async fn rpc(State(s): State<AppState>, headers: HeaderMap, Json(req): Json<Value>) -> Result<Response, AppError> {
    let Some(read_only) = authorized(&s, &headers, &MCP).await? else {
        return Ok((StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE, "Bearer")], "Invalid or expired token").into_response());
    };
    let Some(id) = req.get("id").cloned() else {
        // Notifications (e.g. notifications/initialized) get no reply body.
        return Ok(StatusCode::ACCEPTED.into_response());
    };
    let params = &req["params"];
    let result = match req["method"].as_str().unwrap_or_default() {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = PROTOCOLS.iter().find(|v| **v == asked).unwrap_or(&PROTOCOLS[0]);
            Ok(json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "zuppa", "version": env!("CARGO_PKG_VERSION") },
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": allowed_tools(read_only) })),
        "tools/call" if !allowed(read_only, params["name"].as_str().unwrap_or_default()) => {
            Ok(json!({ "content": [{ "type": "text", "text": "This token is read-only, so it can't use this tool." }], "isError": true }))
        }
        "tools/call" => Ok(call(&s, params["name"].as_str().unwrap_or_default(), &params["arguments"]).await),
        m => Err(json!({ "code": -32601, "message": format!("Method not found: {m}") })),
    };
    let body = match result {
        Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
        Err(e) => json!({ "jsonrpc": "2.0", "id": id, "error": e }),
    };
    Ok(Json(body).into_response())
}

/// The tools a token can use: all, or only those marked `readOnlyHint`.
fn allowed_tools(read_only: bool) -> Vec<Value> {
    let Value::Array(mut all) = tools() else { unreachable!("tools() is an array") };
    all.retain(|t| !read_only || t["annotations"]["readOnlyHint"] == true);
    all
}

pub(crate) fn allowed(read_only: bool, name: &str) -> bool {
    !read_only || allowed_tools(true).iter().any(|t| t["name"] == name)
}

pub(crate) fn tools() -> Value {
    let none = json!({ "type": "object", "properties": {} });
    let id = |key: &str, what: &str| json!({ "type": "object", "properties": { key: { "type": "integer", "description": what } }, "required": [key] });
    // A custom-item tool: (name, type, description) per argument.
    let args = |props: &[(&str, &str, &str)], required: &[&str]| {
        let props: serde_json::Map<String, Value> = props.iter().map(|(n, t, d)| (n.to_string(), json!({ "type": t, "description": d }))).collect();
        json!({ "type": "object", "properties": props, "required": required })
    };
    // `schema` plus an argument with fixed options.
    let options = |mut schema: Value, key: &str, options: &[&str], what: &str| {
        schema["properties"][key] = json!({ "type": "string", "enum": options, "description": what });
        schema
    };
    // `args` plus the files an import leaves out.
    let skipping = |props: &[(&str, &str, &str)], required: &[&str]| {
        let mut schema = args(props, required);
        schema["properties"]["skip"] =
            json!({ "type": "array", "items": { "type": "string" }, "description": "Files to leave out, as the `from` paths preview_import shows" });
        schema
    };
    const EXTERNAL: &[(&str, &str, &str)] = &[("client_id", "integer", "From list_external"), ("hash", "string", "From list_external")];
    // `args` plus the monitoring arguments, the root folder and the profiles; `picks` says what leaving one of these out does.
    let monitoring = |props: &[(&str, &str, &str)], required: &[&str], new: &str, picks: &str| {
        let mut schema = args(props, required);
        schema["properties"]["monitor"] = json!({ "type": "string", "enum": library::MONITOR_OPTIONS,
            "description": "Which albums to monitor: all, future (not released yet), missing (no files yet), existing (with files), first, latest or none" });
        schema["properties"]["monitor_new"] = json!({ "type": "boolean", "description": new });
        for (key, what) in [
            ("root_folder_id", "Where its new downloads go, from list_root_folders. Files already there stay; only the user can move them, in Zuppa"),
            ("quality_profile_id", "From list_quality_profiles"),
            ("metadata_profile_id", "Which release types can be monitored, from list_metadata_profiles"),
        ] {
            schema["properties"][key] = json!({ "type": "integer", "description": format!("{what}. {picks}") });
        }
        schema
    };
    const ARTIST: (&str, &str, &str) = ("artist_id", "integer", "Artist id from list_artists");
    const ALBUM: (&str, &str, &str) = ("album_id", "integer", "Album id from list_albums");
    const TYPE: (&str, &str, &str) = ("type", "string", "Album, EP or Single");
    const DATE: (&str, &str, &str) = ("release_date", "string", "YYYY-MM-DD");
    const LENGTH: (&str, &str, &str) = ("length", "string", "minutes:seconds, like 3:05; empty for unknown");
    json!([
        { "name": "list_artists", "description": "Artists in Zuppa with album, monitored and wanted counts, root folder and profiles. `custom` ones were added by hand.", "inputSchema": none, "annotations": { "readOnlyHint": true } },
        { "name": "list_albums", "description": "An artist's albums: id, title, type, release date, monitored, file count. `custom` ones were added by hand.", "inputSchema": id("artist_id", "Artist id from list_artists"), "annotations": { "readOnlyHint": true } },
        { "name": "list_songs", "description": "An album's tracklist: disc, number, title, length. `custom` ones were added by hand.", "inputSchema": args(&[ALBUM], &["album_id"]), "annotations": { "readOnlyHint": true } },
        { "name": "list_root_folders", "description": "The music folders. Each artist has one, where its new downloads go; an artist added to a folder starts with that folder's profiles and tags.", "inputSchema": none, "annotations": { "readOnlyHint": true } },
        { "name": "list_quality_profiles", "description": "Quality profiles: the formats searches may pick, best first, and the one upgrades stop at (none: no upgrades). Each artist has one.", "inputSchema": none, "annotations": { "readOnlyHint": true } },
        { "name": "list_metadata_profiles", "description": "Metadata profiles: the release types that can be monitored, without those that have an excluded label. Each artist has one.", "inputSchema": none, "annotations": { "readOnlyHint": true } },
        { "name": "wanted", "description": "Monitored albums that need something, with their status and why: missing (released, no files yet), upgrades (files below the quality target) or incomplete (some tracks missing).",
          "inputSchema": options(args(&[], &[]), "tab", &wanted::TABS, "missing if left out"), "annotations": { "readOnlyHint": true } },
        { "name": "downloads", "description": "The 50 most recent downloads with their import state and message, and live progress under `client` while a download client still has them.",
          "inputSchema": args(&[("filter", "string", "Only downloads a client still has that match every term, e.g. `artist:\"pink floyd\" status:stalled -import:imported size:>1gb`. Keys: name, artist, album, client, status (active, done, attention, error, stalled...), import (waiting, review, upgrade, imported, failed, none), size, progress, speed. Plain words match any name, - excludes, a repeated key means or.")], &[]), "annotations": { "readOnlyHint": true } },
        { "name": "calendar", "description": "Monitored albums released today or later, by date. A year or month alone means the exact date isn't announced.", "inputSchema": none, "annotations": { "readOnlyHint": true } },
        { "name": "logs", "description": "Zuppa's log, newest first, up to 100 entries. Use it to find out why something failed.",
          "inputSchema": options(args(&[("query", "string", "Only messages containing this text"), ("before", "integer", "For older entries: the smallest id already seen")], &[]),
                                 "level", &LEVELS, "Least severe level to include; info (everything) if left out"), "annotations": { "readOnlyHint": true } },
        { "name": "list_files", "description": "An album's files on disk: path, size, quality, track, and how sure the match to the album is.", "inputSchema": args(&[ALBUM], &["album_id"]), "annotations": { "readOnlyHint": true } },
        { "name": "list_review", "description": "Files whose album is unsure or unknown, 50 at a time: path, tags, Zuppa's guess and the artists they may belong to (list_albums has their albums; no artists means none of them is in Zuppa yet).",
          "inputSchema": args(&[("offset", "integer", "Files to leave out from the start, for the next page")], &[]), "annotations": { "readOnlyHint": true } },
        { "name": "decide_review", "description": "Settle one file from list_review: accept it as an album's, or skip it so Zuppa ignores the file from now on. Only accept what the path and tags clearly support, and only skip what the user wants ignored: it leaves the queue for good. Changes no files on disk; the Rename page then offers to rename accepted ones.",
          "inputSchema": options(args(&[("file_id", "integer", "File id from list_review"), ("album_id", "integer", "The album, needed to accept")], &["file_id", "action"]), "action", &["accept", "skip"], "What to do with the file") },
        { "name": "preview_import", "description": "Show what importing a finished download would do, for downloads in state review or failed: where each file goes in the library, its tag changes, and whether it is tagged as another album. Changes no files. Returns the plan_id import_download needs.",
          "inputSchema": skipping(&[("download_id", "integer", "Download id from downloads")], &["download_id"]), "annotations": { "readOnlyHint": true } },
        { "name": "import_download", "description": "Import a download into the library exactly as preview_import showed it. Show the user the preview and get their OK first. Never replaces files: if the album already has some, the new ones wait for the user to choose Replace or Discard on the Downloads page.",
          "inputSchema": skipping(&[("download_id", "integer", "Download id from downloads"), ("plan_id", "string", "From preview_import, called with the same skip")], &["download_id", "plan_id"]), "annotations": { "destructiveHint": false } },
        { "name": "list_external", "description": "Torrents in qBittorrent that were added outside Zuppa, 50 at a time.",
          "inputSchema": args(&[("offset", "integer", "Torrents to leave out from the start, for the next page")], &[]), "annotations": { "readOnlyHint": true } },
        { "name": "suggest_external", "description": "Albums in Zuppa that a torrent from list_external looks like, best first, from its name and, once it has finished downloading, its file tags. Empty if none fits: its artist may not be in Zuppa yet.",
          "inputSchema": args(EXTERNAL, &["client_id", "hash"]), "annotations": { "readOnlyHint": true } },
        { "name": "track_external", "description": "Make a torrent from list_external Zuppa's download of an album. A finished one is not imported yet: use preview_import. One still downloading is imported when it finishes, if its files are tagged as the album.",
          "inputSchema": args(&[EXTERNAL[0], EXTERNAL[1], ALBUM], &["client_id", "hash", "album_id"]), "annotations": { "destructiveHint": false } },
        { "name": "preview_rename", "description": "Files whose path or tags would change on Zuppa's Rename page, 50 at a time. Only the user can apply this, on that page.",
          "inputSchema": args(&[("offset", "integer", "Files to leave out from the start, for the next page")], &[]), "annotations": { "readOnlyHint": true } },
        { "name": "scan_library", "description": "Read the music folder again in the background, to pick up added, changed and removed files. Zuppa already does this by itself when files appear or go. When it is done, logs has a message starting with `library scan`.", "inputSchema": none, "annotations": { "destructiveHint": false } },
        { "name": "refresh_artist", "description": "Fetch an official artist's album list again now. Albums the online music database no longer lists are removed from Zuppa, unless they have files or downloads.",
          "inputSchema": args(&[ARTIST], &["artist_id"]), "annotations": { "destructiveHint": false, "idempotentHint": true } },
        { "name": "search_album", "description": "Search indexers for an album now and send the best result to a download client. Returns what happened.", "inputSchema": id("album_id", "Album id from list_albums or wanted"), "annotations": { "destructiveHint": false } },
        { "name": "search_wanted", "description": "Start searching for every wanted album in the background, sending each one's best result to a download client. Can take long and download a lot, so only when the user asked for all of them. Call it again to see the progress; wanted and downloads show the outcome.", "inputSchema": none, "annotations": { "destructiveHint": false } },
        { "name": "find_official_artist", "description": "Search the online music database for artists by name. Returns the artist_mbid that add_official_artist needs.",
          "inputSchema": args(&[("query", "string", "Artist name")], &["query"]), "annotations": { "readOnlyHint": true } },
        { "name": "find_official_album", "description": "Search the online music database for albums, EPs and singles by title. Returns the album_mbid and artist_mbid that add_official_album needs.",
          "inputSchema": args(&[("query", "string", "Album title, optionally with the artist's name")], &["query"]), "annotations": { "readOnlyHint": true } },
        { "name": "add_official_artist", "description": "Add an artist and its whole album list from the online music database. Monitored albums may be searched for and downloaded automatically, so monitor only what the user asked for. An artist already in Zuppa is left as it is. Returns its id.",
          "inputSchema": monitoring(&[("artist_mbid", "string", "From find_official_artist")], &["artist_mbid", "monitor"], "Also monitor albums released later; false if left out", "If left out, Zuppa picks: the folder where its files are or else the first one, and that folder's profiles"), "annotations": { "destructiveHint": false } },
        { "name": "add_official_album", "description": "Monitor one album from the online music database, adding its artist first if needed (the artist's other albums stay unmonitored). Zuppa may then search for it and download it automatically. Returns the ids.",
          "inputSchema": args(&[("album_mbid", "string", "From find_official_album"), ("artist_mbid", "string", "From the same find_official_album result")], &["album_mbid", "artist_mbid"]), "annotations": { "destructiveHint": false } },
        { "name": "monitor_album", "description": "Start or stop monitoring an album. Zuppa may search for monitored albums and download them automatically.",
          "inputSchema": args(&[ALBUM, ("monitored", "boolean", "true to monitor, false to stop")], &["album_id", "monitored"]), "annotations": { "destructiveHint": false, "idempotentHint": true } },
        { "name": "monitor_artist", "description": "Choose which of an artist's albums are monitored, replacing the current choice: albums not picked stop being monitored. Can also change its root folder and profiles. Use monitor_album for a single album.",
          "inputSchema": monitoring(&[ARTIST], &["artist_id", "monitor"], "Also monitor albums released later; unchanged if left out", "Unchanged if left out"), "annotations": { "idempotentHint": true } },
        { "name": "list_releases", "description": "Search indexers for an album and list the results, best first, without downloading. `rejected` says why Zuppa would not pick one itself. Pass a release_id to grab_release.",
          "inputSchema": args(&[ALBUM], &["album_id"]), "annotations": { "readOnlyHint": true } },
        { "name": "grab_release", "description": "Send one release from list_releases to a download client. Check downloads first, so the album isn't downloaded twice.",
          "inputSchema": args(&[ALBUM, ("release_id", "string", "From list_releases for this album")], &["album_id", "release_id"]), "annotations": { "destructiveHint": false } },
        { "name": "retry_download", "description": "Give up on a download that is not imported yet: take it off its download client (its files stay on disk, except those from YouTube), skip that release from now on and search for another in the background. A single song from a YouTube link is downloaded again instead. See downloads or wanted for the outcome.",
          "inputSchema": id("download_id", "Download id from downloads") },
        { "name": "list_covers", "description": "Covers an official album can get, one per release that has one, with a url to look at. Pass a cover_id to set_cover.",
          "inputSchema": args(&[ALBUM], &["album_id"]), "annotations": { "readOnlyHint": true } },
        { "name": "set_cover", "description": "Use a cover from list_covers for an album. It replaces the current one, and a cover the user uploaded can't be brought back, so get their OK first. Changes the cover in Zuppa; cover files already in the album folder are only replaced if the user chose that in Settings.",
          "inputSchema": args(&[ALBUM, ("cover_id", "string", "From list_covers for this album")], &["album_id", "cover_id"]), "annotations": { "destructiveHint": true, "idempotentHint": true } },
        { "name": "list_photos", "description": "Photos an official artist can get, with a url to look at. Pass a url to set_photo.",
          "inputSchema": args(&[ARTIST], &["artist_id"]), "annotations": { "readOnlyHint": true } },
        { "name": "set_photo", "description": "Use a photo from list_photos for an artist. It replaces the current one, and a photo the user uploaded can't be brought back, so get their OK first. Changes the photo in Zuppa; photo files already in the artist folder are only replaced if the user chose that in Settings.",
          "inputSchema": args(&[ARTIST, ("url", "string", "From list_photos for this artist; other addresses are refused")], &["artist_id", "url"]), "annotations": { "destructiveHint": true, "idempotentHint": true } },
        { "name": "link_custom_artist", "description": "Merge a custom artist into its official entry, which is added if needed. Albums with the same type, title and year become one, the others move over as custom albums, and the custom artist is gone. Can't be undone, and many artists share a name: show the user the find_official_artist result and get their OK first. Files still in list_review lose their guess if the names differ, so settle those first. Files on disk are not changed. Returns the official artist's id.",
          "inputSchema": args(&[ARTIST, ("artist_mbid", "string", "From find_official_artist")], &["artist_id", "artist_mbid"]), "annotations": { "destructiveHint": true } },
        { "name": "add_custom_artist", "description": "Add an artist by hand, only for one MusicBrainz doesn't list. Check list_artists first. Returns its id.",
          "inputSchema": args(&[("name", "string", "Artist name")], &["name"]), "annotations": { "destructiveHint": false } },
        { "name": "add_custom_album", "description": "Add an album, EP or single by hand to any artist, only for a release MusicBrainz doesn't list yet. Check list_albums first. It starts monitored, so from its release date Zuppa may search for it and download it automatically. Returns its id.",
          "inputSchema": args(&[ARTIST, ("title", "string", "Album title"), TYPE, DATE], &["artist_id", "title", "type", "release_date"]), "annotations": { "destructiveHint": false } },
        { "name": "add_custom_song", "description": "Add one song to any album's tracklist. Check list_songs first.",
          "inputSchema": args(&[ALBUM, ("number", "integer", "Track number"), ("title", "string", "Song title"), ("disc", "integer", "Disc number, 1 if left out"), LENGTH], &["album_id", "number", "title"]), "annotations": { "destructiveHint": false } },
        { "name": "edit_custom_artist", "description": "Rename a custom artist. Files on disk keep their names until the user applies the change on Zuppa's Rename page.",
          "inputSchema": args(&[ARTIST, ("name", "string", "New name")], &["artist_id", "name"]) },
        { "name": "edit_custom_album", "description": "Change a custom album; what is left out stays as it is. Files on disk keep their names until the user applies the change on Zuppa's Rename page.",
          "inputSchema": args(&[ALBUM, ("title", "string", "New title"), TYPE, DATE], &["album_id"]) },
        { "name": "edit_custom_song", "description": "Change a custom song, found by its current disc and number; what is left out stays as it is.",
          "inputSchema": args(&[ALBUM, ("disc", "integer", "Current disc number"), ("number", "integer", "Current track number"), ("title", "string", "New title"), LENGTH,
                                ("new_disc", "integer", "Disc to move it to"), ("new_number", "integer", "Track number to move it to")], &["album_id", "disc", "number"]) },
        { "name": "remove_custom_artist", "description": "Remove a custom artist that has no albums. Can't be undone.",
          "inputSchema": args(&[ARTIST], &["artist_id"]), "annotations": { "destructiveHint": true } },
        { "name": "remove_custom_album", "description": "Remove a custom album and its songs from Zuppa. Files stay on disk. Can't be undone.",
          "inputSchema": args(&[ALBUM], &["album_id"]), "annotations": { "destructiveHint": true } },
        { "name": "remove_custom_song", "description": "Take a custom song off an album's tracklist. Its file stays on disk.",
          "inputSchema": args(&[ALBUM, ("disc", "integer", "Disc number"), ("number", "integer", "Track number")], &["album_id", "disc", "number"]), "annotations": { "destructiveHint": true } },
    ])
}

/// Why a tool failed, so that the REST API can pick a status.
#[derive(Debug, PartialEq)]
pub(crate) enum ToolError {
    /// Wrong arguments, or something Zuppa won't do; the text says why.
    Refused(String),
    /// An indexer, download client or metadata source failed.
    Upstream(String),
    Internal(String),
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Refused(m) | Self::Upstream(m) | Self::Internal(m)) = self;
        f.write_str(m)
    }
}

impl From<String> for ToolError {
    fn from(m: String) -> Self {
        Self::Refused(m)
    }
}

impl From<&str> for ToolError {
    fn from(m: &str) -> Self {
        Self::Refused(m.into())
    }
}

fn internal(e: impl std::fmt::Display) -> ToolError {
    ToolError::Internal(e.to_string())
}

pub(crate) fn sort_error(e: anyhow::Error) -> ToolError {
    let text = format!("{e:#}");
    if e.chain().any(|c| c.is::<sqlx::Error>()) {
        ToolError::Internal(text)
    } else if e.chain().any(|c| c.is::<reqwest::Error>() || c.is::<crate::sources::Outside>()) {
        ToolError::Upstream(text)
    } else if e.chain().any(|c| c.is::<std::io::Error>()) {
        ToolError::Internal(text)
    } else {
        ToolError::Refused(text)
    }
}

/// A required id argument.
fn id(args: &Value, key: &str) -> Result<i64, String> {
    match &args[key] {
        Value::Null => Err(format!("{key} is required")),
        v => v.as_i64().ok_or_else(|| format!("{key} must be a whole number")),
    }
}

/// An optional disc or track number.
fn number(args: &Value, key: &str) -> Result<Option<i32>, String> {
    if args[key].is_null() {
        return Ok(None);
    }
    i32::try_from(id(args, key)?).map(Some).map_err(|_| format!("{key} is too large"))
}

fn text(args: &Value, key: &str) -> Result<Option<String>, String> {
    match &args[key] {
        Value::Null => Ok(None),
        v => v.as_str().map(|t| Some(t.to_owned())).ok_or_else(|| format!("{key} must be text")),
    }
}

fn flag(args: &Value, key: &str) -> Result<Option<bool>, String> {
    match &args[key] {
        Value::Null => Ok(None),
        v => v.as_bool().map(Some).ok_or_else(|| format!("{key} must be true or false")),
    }
}

fn mbid(args: &Value, key: &str) -> Result<uuid::Uuid, String> {
    needed(text(args, key)?, key)?.parse().map_err(|_| format!("{key} must be an id from the official artist or album search"))
}

/// The `monitor` argument; `set_monitoring` would silently ignore an unknown one.
fn monitor_option(args: &Value) -> Result<String, String> {
    let option = needed(text(args, "monitor")?, "monitor")?;
    if library::MONITOR_OPTIONS.contains(&option.as_str()) {
        Ok(option)
    } else {
        Err(format!("monitor must be one of: {}", library::MONITOR_OPTIONS.join(", ")))
    }
}

/// An optional list of texts.
fn texts(args: &Value, key: &str) -> Result<Vec<String>, String> {
    let wrong = || format!("{key} must be a list of texts");
    match &args[key] {
        Value::Null => Ok(vec![]),
        v => v.as_array().ok_or_else(wrong)?.iter().map(|t| t.as_str().map(str::to_owned).ok_or_else(wrong)).collect(),
    }
}

/// Where a page of results starts.
fn offset(args: &Value) -> Result<usize, String> {
    usize::try_from(number(args, "offset")?.unwrap_or(0)).map_err(|_| "offset can't be negative".into())
}

fn needed<T>(value: Option<T>, key: &str) -> Result<T, String> {
    value.ok_or_else(|| format!("{key} is required"))
}

/// Refuses an edit that names none of its editable arguments (e.g. a misspelled one), instead of reporting success.
fn changes(args: &Value, keys: &[&str]) -> Result<(), String> {
    if keys.iter().any(|k| !args[*k].is_null()) { Ok(()) } else { Err(format!("Give at least one of: {}", keys.join(", "))) }
}

/// A release `list_releases` showed. Links stay here: they can carry the indexer's API key, and
/// `grab_release` must only send what a search found.
pub(crate) struct Listed {
    pub(crate) id: uuid::Uuid,
    pub(crate) album: i64,
    pub(crate) title: String,
    pub(crate) link: String,
}

/// shortcut: in memory, so a restart or 500 newer results mean listing again; move to a table if that gets in the way.
static LISTED: std::sync::Mutex<std::collections::VecDeque<Listed>> = std::sync::Mutex::new(std::collections::VecDeque::new());
const MAX_LISTED: usize = 500;
/// Results per `list_releases` answer, to keep it short.
const MAX_RELEASES: usize = 30;

pub(crate) fn remember(r: Listed) {
    let mut listed = LISTED.lock().unwrap();
    if listed.len() == MAX_LISTED {
        listed.pop_front();
    }
    listed.push_back(r);
}

/// Album, title and link of a listed release, for Lidarr's API, which names only the release.
pub(crate) fn listed_any(id: uuid::Uuid) -> Option<(i64, String, String)> {
    LISTED.lock().unwrap().iter().find(|r| r.id == id).map(|r| (r.album, r.title.clone(), r.link.clone()))
}

/// Title and link of a release listed for this album.
fn listed(album: i64, id: uuid::Uuid) -> Option<(String, String)> {
    LISTED.lock().unwrap().iter().find(|r| r.id == id && r.album == album).map(|r| (r.title.clone(), r.link.clone()))
}

/// An optional argument that must be one of `options`, the first one if left out.
fn choice(args: &Value, key: &str, options: &[&'static str]) -> Result<&'static str, String> {
    let Some(v) = text(args, key)? else { return Ok(options[0]) };
    options.iter().copied().find(|o| *o == v).ok_or_else(|| format!("{key} must be one of: {}", options.join(", ")))
}

const LEVELS: [&str; 3] = ["info", "warn", "error"];

/// Shows what the Wanted, Downloads, Calendar, Logs and album pages show.
async fn read_tool(s: &AppState, name: &str, args: &Value) -> Result<Value, ToolError> {
    let db = &s.db;
    let e = sort_error;
    let sql = internal;
    match name {
        "wanted" => wanted::overview(db, choice(args, "tab", &wanted::TABS)?).await.map_err(e),
        "downloads" => downloads::overview(db, &text(args, "filter")?.unwrap_or_default()).await.map_err(e),
        "calendar" => calendar::upcoming(db).await.map_err(sql),
        "logs" => {
            let before = if args["before"].is_null() { None } else { Some(id(args, "before")?) };
            logs::entries(db, choice(args, "level", &LEVELS)?.into(), text(args, "query")?.unwrap_or_default(), before).await.map_err(sql)
        }
        "list_files" => {
            let album = id(args, "album_id")?;
            album_exists(db, album).await?;
            let quality = crate::settings::default_quality(db).await.map_err(sql)?;
            let files: Vec<FileRow> = sqlx::query_as(
                "SELECT path, size, format, bitrate, bit_depth, disc, track, title, match_confidence, manual_release_group_id IS NOT NULL AS confirmed
                 FROM files WHERE release_group_id = $1 ORDER BY disc, track, path",
            )
            .bind(album)
            .fetch_all(db)
            .await
            .map_err(sql)?;
            Ok(files
                .iter()
                .map(|f| {
                    json!({ "path": f.path, "size_mb": f.size / 1_048_576, "type": f.format, "bitrate_kbps": f.bitrate, "bit_depth": f.bit_depth,
                            "quality": quality.file_format(&f.format, f.bitrate, f.bit_depth).map(|q| &q.name), "disc": f.disc, "number": f.track,
                            "title": f.title, "match_percent": f.match_confidence.map(|c| (c * 100.0).round() as i32), "match_confirmed": f.confirmed })
                })
                .collect())
        }
        "list_review" => library::review_overview(db, offset(args)?).await.map_err(sql),
        "preview_rename" => library::rename_overview(db, offset(args)?).await.map_err(sql),
        _ => upkeep_tool(s, name, args).await,
    }
}

/// Scans the library, refreshes artists and settles the review queue.
async fn upkeep_tool(s: &AppState, name: &str, args: &Value) -> Result<Value, ToolError> {
    let db = &s.db;
    let sql = internal;
    match name {
        "scan_library" => {
            let last = library::setting(db, "library.last_scan").await.map_err(sql)?;
            let status =
                if crate::jobs::enqueue_once(db, "library_scan", Value::Null).await.map_err(sql)? { "Scan queued." } else { "A scan is already queued." };
            Ok(json!({ "status": status, "previous_result": last }))
        }
        "refresh_artist" => {
            let artist = id(args, "artist_id")?;
            let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM artists WHERE id = $1)").bind(artist).fetch_one(db).await.map_err(sql)?;
            if !exists {
                return Err(NO_ARTIST.into());
            }
            match library::refresh_one(db, artist).await.map_err(sort_error)? {
                Some((added, removed)) => Ok(json!({ "albums_added": added, "albums_removed": removed })),
                None => Err("This artist was added by hand, so there is no album list to fetch.".into()),
            }
        }
        "decide_review" => {
            let file = id(args, "file_id")?;
            let album = match needed(text(args, "action")?, "action")?.as_str() {
                "accept" => Some(id(args, "album_id")?),
                "skip" => None,
                _ => return Err("action must be accept or skip".into()),
            };
            if let Some(album) = album {
                album_exists(db, album).await?;
            }
            // The user's own decisions and sure matches are not up for change here.
            if !library::in_review(db, file).await.map_err(sql)? {
                return Err("This file isn't waiting for review.".into());
            }
            if library::record_review(db, &[file], album).await.map_err(sql)? { Ok(json!("Saved.")) } else { Err("The file or album is gone.".into()) }
        }
        _ => import_tool(s, name, args).await,
    }
}

/// Previews and runs imports, and takes over torrents added outside Zuppa.
async fn import_tool(s: &AppState, name: &str, args: &Value) -> Result<Value, ToolError> {
    let db = &s.db;
    let e = sort_error;
    match name {
        "preview_import" => downloads::preview_for_mcp(db, id(args, "download_id")?, &texts(args, "skip")?).await.map_err(e),
        "import_download" => {
            let (download, skip, plan) = (id(args, "download_id")?, texts(args, "skip")?, needed(text(args, "plan_id")?, "plan_id")?);
            // Spawned so that a client hanging up can't stop it halfway.
            let db = db.clone();
            let done = tokio::spawn(async move { downloads::import_previewed(&db, download, &skip, &plan).await }).await;
            let (state, message) = done.map_err(internal)?.map_err(e)?;
            if state == "failed" { Err(internal(message)) } else { Ok(json!({ "state": state, "message": message })) }
        }
        "list_external" => external::overview(db, offset(args)?).await.map_err(e),
        "suggest_external" => external::suggestions(db, id(args, "client_id")?, &needed(text(args, "hash")?, "hash")?).await.map_err(e),
        "track_external" => {
            let (client, hash, album) = (id(args, "client_id")?, needed(text(args, "hash")?, "hash")?, id(args, "album_id")?);
            album_exists(db, album).await?;
            let db = db.clone();
            let done = tokio::spawn(async move {
                let (id, t) = external::track(&db, client, &hash, album).await?;
                if t.done() {
                    // The Downloads page shows this next to its Import button.
                    let sql = "UPDATE downloads SET message = 'Taken over; check the files before importing' WHERE id = $1 AND state = 'review'";
                    sqlx::query(sql).bind(id).execute(&db).await?;
                }
                anyhow::Ok((id, t.done()))
            });
            let (id, finished) = done.await.map_err(internal)?.map_err(e)?;
            let next = if finished { "Nothing is imported yet: preview the import first." } else { "Zuppa imports it when it finishes downloading." };
            Ok(json!({ "download_id": id, "next": next }))
        }
        _ => official_tool(s, name, args).await,
    }
}

#[derive(sqlx::FromRow)]
struct FileRow {
    path: String,
    size: i64,
    format: String,
    bitrate: Option<i32>,
    bit_depth: Option<i32>,
    disc: Option<i32>,
    track: Option<i32>,
    title: Option<String>,
    match_confidence: Option<f32>,
    /// Pinned to the album by the user or an import, not guessed.
    confirmed: bool,
}

const NO_ARTIST: &str = "No artist has this artist_id";
const NO_ALBUM: &str = "No album has this album_id";

async fn album_exists(db: &sqlx::PgPool, id: i64) -> Result<(), ToolError> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM release_groups WHERE id = $1)").bind(id).fetch_one(db).await.map_err(internal)?;
    if exists { Ok(()) } else { Err(NO_ALBUM.into()) }
}

/// The root folder and profiles to give an artist, all existing.
async fn picked(db: &sqlx::PgPool, args: &Value) -> Result<Picked, ToolError> {
    let find = async |key: &str, sql: &'static str| {
        if args[key].is_null() {
            return Ok(String::new());
        }
        let found: Option<i64> = sqlx::query_scalar(sql).bind(id(args, key)?).fetch_optional(db).await.map_err(internal)?;
        found.map(|i| i.to_string()).ok_or_else(|| ToolError::from(format!("Nothing has this {key}")))
    };
    Ok(Picked {
        root_folder: find("root_folder_id", "SELECT id FROM root_folders WHERE id = $1").await?,
        quality_profile: find("quality_profile_id", "SELECT id FROM quality_profiles WHERE id = $1").await?,
        metadata_profile: find("metadata_profile_id", "SELECT id FROM metadata_profiles WHERE id = $1").await?,
        move_files: None,
    })
}

/// Adds official items, sets monitoring, picks covers and photos, and picks and retries releases.
async fn official_tool(s: &AppState, name: &str, args: &Value) -> Result<Value, ToolError> {
    let db = &s.db;
    let e = sort_error;
    let sql = internal;
    let query = || match text(args, "query")? {
        Some(q) if !q.trim().is_empty() => Ok(q.trim().to_owned()),
        _ => Err("query is required".to_string()),
    };
    match name {
        "find_official_artist" => {
            let found = metadata::search_artists(db, &query()?).await.map_err(e)?;
            Ok(found.iter().map(|a| json!({ "artist_mbid": a.id, "name": a.name, "disambiguation": a.disambiguation, "country": a.country })).collect())
        }
        "find_official_album" => {
            let found = metadata::search_albums(db, &query()?).await.map_err(e)?;
            Ok(found
                .iter()
                .map(|a| json!({ "album_mbid": a.id, "title": a.title, "type": a.primary_type, "release_date": a.date, "artist_mbid": a.artist_id, "artist": a.artist }))
                .collect())
        }
        "add_official_artist" => {
            let (artist, monitor) = (mbid(args, "artist_mbid")?, monitor_option(args)?);
            let monitor_new = flag(args, "monitor_new")?.unwrap_or(false);
            let (id, new) = library::add_official_artist(db, artist, &monitor, monitor_new, &picked(db, args).await?).await.map_err(e)?;
            Ok(json!({ "artist_id": id, "already_in_library": !new }))
        }
        "add_official_album" => {
            let (artist, album) = library::add_official_album(db, mbid(args, "artist_mbid")?, mbid(args, "album_mbid")?, false).await.map_err(e)?;
            match album {
                Some(album) => Ok(json!({ "artist_id": artist, "album_id": album })),
                None => {
                    Err(format!("The artist is in Zuppa (artist_id {artist}), but its album list doesn't have this album, so nothing was monitored.").into())
                }
            }
        }
        "monitor_album" => {
            let (album, on) = (id(args, "album_id")?, needed(flag(args, "monitored")?, "monitored")?);
            let hit = sqlx::query("UPDATE release_groups SET monitored = $2 WHERE id = $1").bind(album).bind(on).execute(db).await.map_err(sql)?;
            if hit.rows_affected() == 1 { Ok(json!("Saved.")) } else { Err(NO_ALBUM.into()) }
        }
        "monitor_artist" => {
            let (artist, monitor, new) = (id(args, "artist_id")?, monitor_option(args)?, flag(args, "monitor_new")?);
            let now: Option<bool> = sqlx::query_scalar("SELECT monitor_new FROM artists WHERE id = $1").bind(artist).fetch_optional(db).await.map_err(sql)?;
            let now = now.ok_or(NO_ARTIST)?;
            library::set_monitoring(db, artist, &monitor, new.unwrap_or(now), &picked(db, args).await?).await.map_err(e)?;
            Ok(json!("Saved."))
        }
        "list_releases" => {
            let album = id(args, "album_id")?;
            album_exists(db, album).await?;
            let (found, errors) = library::search_album(db, album).await.map_err(e)?;
            let total = found.len();
            let releases: Vec<Value> = found
                .into_iter()
                .take(MAX_RELEASES)
                .map(|(score, r)| {
                    let id = uuid::Uuid::new_v4();
                    let shown = json!({ "release_id": id, "title": r.title, "size_mb": r.size / 1_048_576, "seeders": r.seeders, "indexer": r.indexer,
                                        "score": score.as_ref().ok(), "rejected": score.as_ref().err() });
                    remember(Listed { id, album, title: r.title, link: r.link });
                    shown
                })
                .collect();
            Ok(json!({ "found": total, "releases": releases, "errors": errors }))
        }
        "search_wanted" => {
            let running = *downloads::PROGRESS.lock().unwrap();
            if let Some((done, total)) = running {
                return Ok(json!(format!("A search is already running: {done} of {total} albums done.")));
            }
            let db = db.clone();
            tokio::spawn(async move {
                if let Err(e) = downloads::search_wanted(&db, true, None, None).await {
                    tracing::warn!("searching wanted albums: {e:#}");
                }
            });
            Ok(json!("Search started."))
        }
        "grab_release" => {
            let album = id(args, "album_id")?;
            let release = needed(text(args, "release_id")?, "release_id")?;
            let (title, link) = release.parse().ok().and_then(|r| listed(album, r)).ok_or("Unknown release_id for this album; list the releases again")?;
            library::send(db, album, &title, &link).await.map_err(e)?;
            Ok(json!(format!("Sent “{title}”; follow it in the downloads.")))
        }
        "retry_download" => {
            let download = id(args, "download_id")?;
            let row: Option<(String, String)> =
                sqlx::query_as("SELECT state, message FROM downloads WHERE id = $1").bind(download).fetch_optional(db).await.map_err(sql)?;
            let (state, message) = row.ok_or("No download has this download_id")?;
            // Retrying an ignored one would let other albums pick it again.
            if message == "Ignored" {
                return Err("The user chose to ignore this release; search for the album instead.".into());
            }
            if !["downloading", "review", "failed"].contains(&state.as_str()) {
                return Err("This download is already imported or waits for the user on the Downloads page.".into());
            }
            // Spawned so that a client hanging up can't stop it halfway.
            let db = db.clone();
            tokio::spawn(async move { downloads::retry_search(&db, download, &state, false).await }).await.map_err(internal)?.map_err(e)?;
            Ok(json!("Taken off the client; searching for another release."))
        }
        "list_covers" => library::covers_overview(db, id(args, "album_id")?).await.map_err(e),
        "set_cover" => {
            let cover = needed(text(args, "cover_id")?, "cover_id")?.parse().map_err(|_| "cover_id must be the id of a listed cover")?;
            library::pick_cover(db, id(args, "album_id")?, cover).await.map(|()| json!("Saved.")).map_err(e)
        }
        "list_photos" => library::photos_overview(db, id(args, "artist_id")?).await.map_err(e),
        "set_photo" => {
            let url = needed(text(args, "url")?, "url")?;
            library::pick_photo(db, id(args, "artist_id")?, &url).await.map(|()| json!("Saved.")).map_err(e)
        }
        _ => custom_tool(s, name, args).await,
    }
}

/// Lists songs, and adds, edits, links and removes custom items.
async fn custom_tool(s: &AppState, name: &str, args: &Value) -> Result<Value, ToolError> {
    let db = &s.db;
    let e = sort_error;
    match name {
        "list_songs" => {
            let album = id(args, "album_id")?;
            custom::load_tracklist(db, album).await.map_err(e)?;
            rows(
                s,
                "SELECT disc, position AS number, title, custom,
                       (length_ms / 60000) || ':' || lpad((length_ms / 1000 % 60)::text, 2, '0') AS length
                     FROM tracks WHERE release_group_id = $1 ORDER BY disc, position",
                Some(album),
            )
            .await
        }
        "add_custom_artist" => {
            let f = ArtistForm { name: needed(text(args, "name")?, "name")? };
            custom::create_artist(db, &f).await.map(|id| json!({ "artist_id": id })).map_err(e)
        }
        "edit_custom_artist" => {
            let artist = id(args, "artist_id")?;
            let f = ArtistForm { name: needed(text(args, "name")?, "name")? };
            custom::update_artist(db, artist, &f).await.map(|()| json!("Saved.")).map_err(e)
        }
        "link_custom_artist" => {
            let (artist, official) = (id(args, "artist_id")?, mbid(args, "artist_mbid")?);
            // Spawned so that a client hanging up can't stop it halfway.
            let db = db.clone();
            let done = tokio::spawn(async move { custom::link_artist(&db, artist, official).await }).await;
            done.map_err(internal)?.map(|id| json!({ "artist_id": id })).map_err(e)
        }
        "add_custom_album" => {
            let artist = id(args, "artist_id")?;
            let f = AlbumForm {
                title: needed(text(args, "title")?, "title")?,
                kind: needed(text(args, "type")?, "type")?,
                date: needed(text(args, "release_date")?, "release_date")?,
            };
            custom::create_album(db, artist, &f).await.map(|id| json!({ "album_id": id })).map_err(e)
        }
        "edit_custom_album" => {
            let album = id(args, "album_id")?;
            changes(args, &["title", "type", "release_date"])?;
            let now = custom::album(db, album).await.map_err(e)?;
            let f = AlbumForm {
                title: text(args, "title")?.unwrap_or(now.title),
                kind: text(args, "type")?.unwrap_or(now.kind),
                date: text(args, "release_date")?.unwrap_or(now.date),
            };
            custom::update_album(db, album, &f).await.map(|()| json!("Saved.")).map_err(e)
        }
        "add_custom_song" => {
            let album = id(args, "album_id")?;
            let f = SongForm {
                disc: number(args, "disc")?.unwrap_or(1),
                position: needed(number(args, "number")?, "number")?,
                title: needed(text(args, "title")?, "title")?,
                length: text(args, "length")?.unwrap_or_default(),
            };
            custom::create_song(db, album, &f).await.map(|()| json!({ "disc": f.disc, "number": f.position })).map_err(e)
        }
        "edit_custom_song" => {
            let album = id(args, "album_id")?;
            let at = (needed(number(args, "disc")?, "disc")?, needed(number(args, "number")?, "number")?);
            changes(args, &["title", "length", "new_disc", "new_number"])?;
            let songs = custom::songs(db, album).await.map_err(internal)?;
            let now = songs.into_iter().find(|c| (c.disc, c.position) == at).ok_or(custom::NOT_CUSTOM_SONG)?;
            let f = SongForm {
                disc: number(args, "new_disc")?.unwrap_or(now.disc),
                position: number(args, "new_number")?.unwrap_or(now.position),
                length: text(args, "length")?.unwrap_or_else(|| now.length()),
                title: text(args, "title")?.unwrap_or(now.title),
            };
            custom::update_song(db, album, at, &f).await.map(|()| json!("Saved.")).map_err(e)
        }
        "remove_custom_artist" => custom::delete_empty_artist(db, id(args, "artist_id")?).await.map(|()| json!("Removed.")).map_err(e),
        "remove_custom_album" => custom::delete_idle_album(db, id(args, "album_id")?).await.map(|()| json!("Removed.")).map_err(e),
        "remove_custom_song" => {
            let album = id(args, "album_id")?;
            let at = (needed(number(args, "disc")?, "disc")?, needed(number(args, "number")?, "number")?);
            let removed = custom::delete_song(db, album, at).await.map_err(internal)?;
            if removed { Ok(json!("Removed.")) } else { Err(custom::NOT_CUSTOM_SONG.into()) }
        }
        _ => Err(format!("Unknown tool: {name}").into()),
    }
}

/// Runs a tool; failures come back as `isError` results so the model sees them.
async fn call(s: &AppState, name: &str, args: &Value) -> Value {
    match run(s, name, args).await {
        Ok(v) => json!({ "content": [{ "type": "text", "text": v.to_string() }] }),
        Err(e) => json!({ "content": [{ "type": "text", "text": e.to_string() }], "isError": true }),
    }
}

/// Runs a tool, for MCP and the REST API. The caller checks that the key may use it.
pub(crate) async fn run(s: &AppState, name: &str, args: &Value) -> Result<Value, ToolError> {
    match name {
        "list_artists" => {
            rows(
                s,
                "SELECT a.id, a.name, a.custom, a.root_folder_id, a.quality_profile_id, a.metadata_profile_id, count(r.id) AS albums, count(r.id) FILTER (WHERE r.monitored) AS monitored,
                   count(r.id) FILTER (WHERE r.monitored AND NOT EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id)) AS wanted
                 FROM artists a LEFT JOIN release_groups r ON r.artist_id = a.id GROUP BY a.id ORDER BY a.sort_name",
                None,
            )
            .await
        }
        "list_root_folders" => {
            rows(
                s,
                "SELECT id, name, path, coalesce(quality_profile_id, default_quality_profile()) AS quality_profile_id,
                   coalesce(metadata_profile_id, default_metadata_profile()) AS metadata_profile_id,
                   ARRAY(SELECT t.label FROM tags t JOIN root_folder_tags x ON x.tag_id = t.id WHERE x.root_folder_id = d.id ORDER BY t.label) AS tags,
                   (SELECT count(*) FROM artists WHERE root_folder_id = d.id) AS artists
                 FROM root_folders d ORDER BY id",
                None,
            )
            .await
        }
        "list_quality_profiles" => {
            rows(
                s,
                "SELECT id, name, coalesce(id = default_quality_profile(), false) AS is_default,
                   ARRAY(SELECT f.name FROM unnest(format_ids) WITH ORDINALITY x(id, n) JOIN formats f ON f.id = x.id ORDER BY x.n) AS formats,
                   (SELECT name FROM formats WHERE id = upgrade_until) AS upgrade_until
                 FROM quality_profiles ORDER BY id",
                None,
            )
            .await
        }
        "list_metadata_profiles" => {
            rows(s, "SELECT id, name, id = default_metadata_profile() AS is_default, types, exclude FROM metadata_profiles ORDER BY id", None).await
        }
        "list_albums" => match args["artist_id"].as_i64() {
            Some(a) => {
                rows(
                    s,
                    "SELECT r.id, r.title, r.primary_type, r.first_release_date, r.monitored, r.custom,
                       (SELECT count(*) FROM files f WHERE f.release_group_id = r.id) AS files
                     FROM release_groups r WHERE r.artist_id = $1 ORDER BY r.first_release_date",
                    Some(a),
                )
                .await
            }
            None => Err("artist_id is required".into()),
        },
        "search_album" => match args["album_id"].as_i64() {
            Some(album) => match album_exists(&s.db, album).await {
                Ok(()) => downloads::search_album_now(&s.db, album).await.map(|note| json!(note)).map_err(sort_error),
                Err(e) => Err(e),
            },
            None => Err("album_id is required".into()),
        },
        _ => read_tool(s, name, args).await,
    }
}

/// Runs a query (with an optional single bigint bind) and returns the rows as a JSON array.
async fn rows(s: &AppState, sql: &str, arg: Option<i64>) -> Result<Value, ToolError> {
    let sql = format!("SELECT coalesce(json_agg(t), '[]'::json)::text FROM ({sql}) t");
    let mut q = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql));
    if let Some(a) = arg {
        q = q.bind(a);
    }
    let text = q.fetch_one(&s.db).await.map_err(internal)?;
    serde_json::from_str(&text).map_err(internal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn folders_and_profiles(db: sqlx::PgPool) {
        sqlx::raw_sql(
            "INSERT INTO root_folders (id, name, path) VALUES (9, 'Two', '/two'); INSERT INTO metadata_profiles (id, name, types, exclude) VALUES (9, 'M', '{EP}', '{}');
             INSERT INTO artists (id, mbid, name, sort_name) VALUES (5, gen_random_uuid(), 'A', 'A')",
        )
        .execute(&db)
        .await
        .unwrap();
        let s = AppState { db };
        let get = async |tool: &str| run(&s, tool, &json!({})).await.unwrap();
        let quality = get("list_quality_profiles").await[0].clone();
        assert!(quality["is_default"] == true && !quality["formats"].as_array().unwrap().is_empty(), "{quality}");
        assert_eq!(get("list_metadata_profiles").await[1], json!({ "id": 9, "name": "M", "is_default": false, "types": ["EP"], "exclude": [] }));
        let before = get("list_artists").await[0].clone();
        assert!(before["root_folder_id"] == 1 && before["quality_profile_id"] == quality["id"], "{before}");

        let set = async |more: Value| {
            let mut args = json!({ "artist_id": 5, "monitor": "none" });
            args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            run(&s, "monitor_artist", &args).await
        };
        assert_eq!(set(json!({ "root_folder_id": 8, "metadata_profile_id": 9 })).await, Err("Nothing has this root_folder_id".into()));
        set(json!({})).await.unwrap();
        assert_eq!(get("list_artists").await[0], before);
        set(json!({ "root_folder_id": 9, "metadata_profile_id": 9 })).await.unwrap();
        let after = get("list_artists").await[0].clone();
        assert_eq!((&after["root_folder_id"], &after["metadata_profile_id"], &after["quality_profile_id"]), (&json!(9), &json!(9), &quality["id"]));
        assert_eq!(get("list_root_folders").await[1]["artists"], 1);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn hanging_up_does_not_stop_a_retry(db: sqlx::PgPool) {
        let download: i64 = sqlx::query_scalar(
            "WITH a AS (INSERT INTO artists (mbid, name, sort_name) VALUES (gen_random_uuid(), 'A', 'A') RETURNING id),
                  r AS (INSERT INTO release_groups (artist_id, mbid, title) SELECT id, gen_random_uuid(), 'B' FROM a RETURNING id)
             INSERT INTO downloads (release_group_id, title) SELECT id, 'T' FROM r RETURNING id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        // An import is running, and the client gives up while the retry waits for it.
        let import = downloads::IMPORTING.lock().await;
        let (s, args) = (AppState { db: db.clone() }, json!({ "download_id": download }));
        assert!(tokio::time::timeout(std::time::Duration::from_secs(1), run(&s, "retry_download", &args)).await.is_err());
        drop(import);
        for _ in 0..100 {
            if sqlx::query_scalar::<_, String>("SELECT state FROM downloads").fetch_one(&db).await.unwrap() == "failed" {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the download was not retried");
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn retry_spares_a_finished_import(db: sqlx::PgPool) {
        let download: i64 = sqlx::query_scalar(
            "WITH a AS (INSERT INTO artists (mbid, name, sort_name) VALUES (gen_random_uuid(), 'A', 'A') RETURNING id),
                  r AS (INSERT INTO release_groups (artist_id, mbid, title) SELECT id, gen_random_uuid(), 'B' FROM a RETURNING id)
             INSERT INTO downloads (release_group_id, title) SELECT id, 'T' FROM r RETURNING id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let import = downloads::IMPORTING.lock().await;
        let s = AppState { db: db.clone() };
        let asked = tokio::spawn(async move { run(&s, "retry_download", &json!({ "download_id": download })).await });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        sqlx::query("UPDATE downloads SET state = 'imported'").execute(&db).await.unwrap();
        drop(import);
        assert!(matches!(asked.await.unwrap(), Err(ToolError::Refused(m)) if m.contains("finished importing")));
        assert_eq!(sqlx::query_scalar::<_, String>("SELECT state FROM downloads").fetch_one(&db).await.unwrap(), "imported");
    }

    #[test]
    fn key_kinds_differ() {
        assert!(new_token(&API).starts_with("zuppa_api_"));
        assert!(!new_token(&MCP).starts_with("zuppa_api_"));
        assert_ne!(new_token(&API), new_token(&API));
    }

    #[test]
    fn tool_errors_are_sorted() {
        assert!(matches!(sort_error(anyhow::anyhow!("No room")), ToolError::Refused(m) if m == "No room"));
        let db = anyhow::Error::from(sqlx::Error::PoolClosed).context("loading");
        assert!(matches!(sort_error(db), ToolError::Internal(_)));
        let http = reqwest::Client::new().get("not a url").build().unwrap_err();
        assert!(matches!(sort_error(http.into()), ToolError::Upstream(_)));
        assert!(matches!(sort_error(crate::sources::Outside("qBittorrent: down".into()).into()), ToolError::Upstream(m) if m == "qBittorrent: down"));
        let disk = anyhow::Error::from(std::io::Error::other("disk full")).context("copying");
        assert!(matches!(sort_error(disk), ToolError::Internal(_)));
    }

    /// A refused connection has an I/O error underneath, but the service is what failed.
    #[tokio::test]
    async fn an_unreachable_service_is_upstream() {
        let e = reqwest::get("http://127.0.0.1:1/").await.unwrap_err();
        assert!(matches!(sort_error(e.into()), ToolError::Upstream(_)));
    }

    #[test]
    fn tools_have_schemas() {
        for t in tools().as_array().unwrap() {
            let schema = &t["inputSchema"];
            assert_eq!(schema["type"], "object", "{}", t["name"]);
            for r in schema["required"].as_array().into_iter().flatten() {
                assert!(schema["properties"].get(r.as_str().unwrap()).is_some(), "{} requires unknown {r}", t["name"]);
            }
        }
    }

    #[test]
    fn read_only_tokens_cannot_change_anything() {
        let names: Vec<_> = allowed_tools(true).iter().map(|t| t["name"].as_str().unwrap().to_owned()).collect();
        // A new tool must be added here on purpose before a read-only token can use it.
        assert_eq!(
            names,
            [
                "list_artists",
                "list_albums",
                "list_songs",
                "list_root_folders",
                "list_quality_profiles",
                "list_metadata_profiles",
                "wanted",
                "downloads",
                "calendar",
                "logs",
                "list_files",
                "list_review",
                "preview_import",
                "list_external",
                "suggest_external",
                "preview_rename",
                "find_official_artist",
                "find_official_album",
                "list_releases",
                "list_covers",
                "list_photos"
            ]
        );
        assert!(allowed(true, "wanted") && !allowed(true, "grab_release") && !allowed(true, "no_such_tool"));
        assert!(allowed(false, "grab_release"));
    }

    #[test]
    fn choices_default_to_the_first() {
        assert_eq!(choice(&json!({}), "tab", &wanted::TABS), Ok("missing"));
        assert_eq!(choice(&json!({ "tab": "upgrades" }), "tab", &wanted::TABS), Ok("upgrades"));
        assert_eq!(choice(&json!({ "tab": "x" }), "tab", &wanted::TABS), Err("tab must be one of: missing, upgrades, incomplete".into()));
    }

    #[test]
    fn monitoring_arguments_are_checked() {
        assert_eq!(monitor_option(&json!({ "monitor": "latest" })), Ok("latest".into()));
        assert!(monitor_option(&json!({ "monitor": "everything" })).is_err());
        assert!(monitor_option(&json!({})).is_err());
        assert_eq!(flag(&json!({ "on": false }), "on"), Ok(Some(false)));
        assert!(flag(&json!({ "on": "false" }), "on").is_err());
        assert!(mbid(&json!({ "m": "12" }), "m").is_err());
    }

    #[test]
    fn releases_are_grabbed_only_for_their_album() {
        let id = uuid::Uuid::new_v4();
        remember(Listed { id, album: 1, title: "t".into(), link: "magnet:x".into() });
        assert_eq!(listed(1, id), Some(("t".into(), "magnet:x".into())));
        assert_eq!(listed(2, id), None);
        for _ in 0..MAX_LISTED {
            remember(Listed { id: uuid::Uuid::new_v4(), album: 1, title: String::new(), link: String::new() });
        }
        assert_eq!(listed(1, id), None);
    }

    #[test]
    fn arguments_are_checked() {
        let a = json!({ "n": 3, "s": "x", "none": null, "text_number": "3", "half": 1.5, "big": 3_000_000_000_i64 });
        assert_eq!(id(&a, "n"), Ok(3));
        assert_eq!(id(&a, "missing"), Err("missing is required".into()));
        for bad in ["text_number", "half"] {
            assert_eq!(id(&a, bad), Err(format!("{bad} must be a whole number")));
        }
        assert_eq!(number(&a, "none"), Ok(None));
        assert_eq!(number(&a, "big"), Err("big is too large".into()));
        assert_eq!(text(&a, "s"), Ok(Some("x".into())));
        assert_eq!(texts(&json!({ "l": ["a", "b"] }), "l"), Ok(vec!["a".to_owned(), "b".into()]));
        assert_eq!(texts(&a, "missing"), Ok(vec![]));
        assert!(texts(&a, "s").is_err() && texts(&json!({ "l": [1] }), "l").is_err());
        assert!(offset(&json!({ "offset": -1 })).is_err());
        assert_eq!(text(&a, "missing"), Ok(None));
        assert_eq!(text(&a, "n"), Err("n must be text".into()));
    }

    #[test]
    fn edits_need_something_to_change() {
        assert!(changes(&json!({ "album_id": 1, "title": "x" }), &["title", "type"]).is_ok());
        assert_eq!(changes(&json!({ "album_id": 1, "name": "x", "title": null }), &["title", "type"]), Err("Give at least one of: title, type".into()));
    }
}
