//! MCP server (Streamable HTTP, JSON responses only, stateless) at `/mcp`, for AI assistants.
//! Clients authenticate with `Authorization: Bearer <token>`; tokens live in `mcp_tokens`, made on `/settings/mcp`.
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
    auth::User,
    custom::{self, AlbumForm, ArtistForm, SongForm},
    render,
};

const PROTOCOLS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

pub fn routes() -> Router<AppState> {
    Router::new()
        // shortcut: no GET SSE stream (server never pushes); 405 tells clients so, per the spec.
        .route("/mcp", post(rpc).get(|| async { StatusCode::METHOD_NOT_ALLOWED }))
        .route("/settings/mcp", axum::routing::get(page).post(create))
        .route("/settings/mcp/{id}/delete", post(remove))
}

// ---- Tokens page ----

struct TokenView {
    id: i64,
    name: String,
    created: String,
    expires: String,
    expired: bool,
    last_used: String,
}

#[derive(Template)]
#[template(path = "settings_mcp.html")]
struct Page {
    user: Option<User>,
    url: String,
    today: String,
    tokens: Vec<TokenView>,
    created: Option<String>,
    error: Option<&'static str>,
}

async fn show(user: User, s: &AppState, headers: &HeaderMap, created: Option<String>, error: Option<&'static str>) -> Result<Response, AppError> {
    type Row = (i64, String, chrono::DateTime<chrono::Utc>, Option<chrono::DateTime<chrono::Utc>>, Option<chrono::DateTime<chrono::Utc>>);
    let rows: Vec<Row> = sqlx::query_as("SELECT id, name, created_at, expires_at, last_used_at FROM mcp_tokens ORDER BY id")
        .fetch_all(&s.db)
        .await?;
    let now = chrono::Utc::now();
    let day = |t: chrono::DateTime<chrono::Utc>| t.format("%Y-%m-%d").to_string();
    let tokens = rows
        .into_iter()
        .map(|(id, name, created, expires, used)| TokenView {
            id,
            name,
            created: day(created),
            expires: expires.map(day).unwrap_or_else(|| "Never".into()),
            expired: expires.is_some_and(|e| e <= now),
            last_used: used.map(|u| u.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_else(|| "Never".into()),
        })
        .collect();
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("localhost:8080");
    render(Page { user: Some(user), url: format!("http://{host}/mcp"), today: day(now), tokens, created, error })
}

async fn page(user: User, State(s): State<AppState>, headers: HeaderMap) -> Result<Response, AppError> {
    show(user, &s, &headers, None, None).await
}

#[derive(Deserialize)]
struct NewToken {
    name: String,
    #[serde(default)]
    expires: String,
}

async fn create(user: User, State(s): State<AppState>, headers: HeaderMap, Form(f): Form<NewToken>) -> Result<Response, AppError> {
    let name = f.name.trim();
    let expires = match f.expires.trim() {
        "" => None,
        d => match chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d") {
            Ok(d) if d > chrono::Utc::now().date_naive() => Some(d.and_hms_opt(0, 0, 0).unwrap().and_utc()),
            _ => return show(user, &s, &headers, None, Some("Pick an expiry date after today.")).await,
        },
    };
    if name.is_empty() {
        return show(user, &s, &headers, None, Some("A name is required.")).await;
    }
    // Two v4 UUIDs: 244 random bits.
    let token = format!("zuppa_{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    sqlx::query("INSERT INTO mcp_tokens (name, token, expires_at) VALUES ($1, $2, $3)")
        .bind(name)
        .bind(&token)
        .bind(expires)
        .execute(&s.db)
        .await?;
    tracing::info!("MCP token {name} created");
    show(user, &s, &headers, Some(token), None).await
}

async fn remove(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    sqlx::query("DELETE FROM mcp_tokens WHERE id = $1").bind(id).execute(&s.db).await?;
    Ok(Redirect::to("/settings/mcp").into_response())
}

// ---- JSON-RPC endpoint ----

/// True if the bearer token exists and has not expired; records its use.
async fn authorized(s: &AppState, headers: &HeaderMap) -> sqlx::Result<bool> {
    let Some(token) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|t| !t.is_empty())
    else {
        return Ok(false);
    };
    let hit = sqlx::query(
        "UPDATE mcp_tokens SET last_used_at = now() WHERE token = $1 AND (expires_at IS NULL OR expires_at > now())",
    )
    .bind(token.trim())
    .execute(&s.db)
    .await?;
    Ok(hit.rows_affected() == 1)
}

async fn rpc(State(s): State<AppState>, headers: HeaderMap, Json(req): Json<Value>) -> Result<Response, AppError> {
    if !authorized(&s, &headers).await? {
        return Ok((StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE, "Bearer")], "Invalid or expired token").into_response());
    }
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
        "tools/list" => Ok(json!({ "tools": tools() })),
        "tools/call" => Ok(call(&s, params["name"].as_str().unwrap_or_default(), &params["arguments"]).await),
        m => Err(json!({ "code": -32601, "message": format!("Method not found: {m}") })),
    };
    let body = match result {
        Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
        Err(e) => json!({ "jsonrpc": "2.0", "id": id, "error": e }),
    };
    Ok(Json(body).into_response())
}

fn tools() -> Value {
    let none = json!({ "type": "object", "properties": {} });
    let id = |key: &str, what: &str| {
        json!({ "type": "object", "properties": { key: { "type": "integer", "description": what } }, "required": [key] })
    };
    // A custom-item tool: (name, type, description) per argument.
    let args = |props: &[(&str, &str, &str)], required: &[&str]| {
        let props: serde_json::Map<String, Value> =
            props.iter().map(|(n, t, d)| (n.to_string(), json!({ "type": t, "description": d }))).collect();
        json!({ "type": "object", "properties": props, "required": required })
    };
    const ARTIST: (&str, &str, &str) = ("artist_id", "integer", "Artist id from list_artists");
    const ALBUM: (&str, &str, &str) = ("album_id", "integer", "Album id from list_albums");
    const TYPE: (&str, &str, &str) = ("type", "string", "Album, EP or Single");
    const DATE: (&str, &str, &str) = ("release_date", "string", "YYYY-MM-DD");
    const LENGTH: (&str, &str, &str) = ("length", "string", "minutes:seconds, like 3:05; empty for unknown");
    json!([
        { "name": "list_artists", "description": "Artists in Zuppa with album, monitored and wanted counts. `custom` ones were added by hand.", "inputSchema": none },
        { "name": "list_albums", "description": "An artist's albums: id, title, type, release date, monitored, file count. `custom` ones were added by hand.", "inputSchema": id("artist_id", "Artist id from list_artists") },
        { "name": "list_songs", "description": "An album's tracklist: disc, number, title, length. `custom` ones were added by hand.", "inputSchema": args(&[ALBUM], &["album_id"]), "annotations": { "readOnlyHint": true } },
        { "name": "wanted", "description": "Monitored, released albums with no files yet.", "inputSchema": none },
        { "name": "downloads", "description": "The 50 most recent downloads with their state and message.", "inputSchema": none },
        { "name": "search_album", "description": "Search indexers for an album now and send the best result to a download client.", "inputSchema": id("album_id", "Album id from list_albums or wanted") },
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

fn needed<T>(value: Option<T>, key: &str) -> Result<T, String> {
    value.ok_or_else(|| format!("{key} is required"))
}

/// Refuses an edit that names none of its editable arguments (e.g. a misspelled one), instead of reporting success.
fn changes(args: &Value, keys: &[&str]) -> Result<(), String> {
    if keys.iter().any(|k| !args[*k].is_null()) { Ok(()) } else { Err(format!("Give at least one of: {}", keys.join(", "))) }
}

/// Lists songs, and adds, edits and removes custom items.
async fn custom_tool(s: &AppState, name: &str, args: &Value) -> Result<Value, String> {
    let db = &s.db;
    let e = |e: anyhow::Error| format!("{e:#}");
    match name {
        "list_songs" => {
            let album = id(args, "album_id")?;
            custom::load_tracklist(db, album).await.map_err(e)?;
            rows(s, "SELECT disc, position AS number, title, custom,
                       (length_ms / 60000) || ':' || lpad((length_ms / 1000 % 60)::text, 2, '0') AS length
                     FROM tracks WHERE release_group_id = $1 ORDER BY disc, position", Some(album)).await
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
            let songs = custom::songs(db, album).await.map_err(|e| e.to_string())?;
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
            let removed = custom::delete_song(db, album, at).await.map_err(|e| e.to_string())?;
            if removed { Ok(json!("Removed.")) } else { Err(custom::NOT_CUSTOM_SONG.into()) }
        }
        _ => Err(format!("Unknown tool: {name}")),
    }
}

/// Runs a tool; failures come back as `isError` results so the model sees them.
async fn call(s: &AppState, name: &str, args: &Value) -> Value {
    let out = match name {
        "list_artists" => rows(s, "SELECT a.id, a.name, a.custom, count(r.id) AS albums, count(r.id) FILTER (WHERE r.monitored) AS monitored,
                   count(r.id) FILTER (WHERE r.monitored AND NOT EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id)) AS wanted
                 FROM artists a LEFT JOIN release_groups r ON r.artist_id = a.id GROUP BY a.id ORDER BY a.sort_name", None).await,
        "list_albums" => match args["artist_id"].as_i64() {
            Some(a) => rows(s, "SELECT r.id, r.title, r.primary_type, r.first_release_date, r.monitored, r.custom,
                       (SELECT count(*) FROM files f WHERE f.release_group_id = r.id) AS files
                     FROM release_groups r WHERE r.artist_id = $1 ORDER BY r.first_release_date", Some(a)).await,
            None => Err("artist_id is required".into()),
        },
        "wanted" => rows(s, "SELECT r.id, a.name AS artist, r.title, r.first_release_date, r.last_search_note
                 FROM release_groups r JOIN artists a ON a.id = r.artist_id
                 WHERE r.monitored AND r.first_release_date <> '' AND r.first_release_date <= to_char(now(), 'YYYY-MM-DD')
                   AND NOT EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id)
                 ORDER BY a.sort_name, r.first_release_date", None).await,
        "downloads" => rows(s, "SELECT d.id, a.name AS artist, r.title AS album, d.title, d.state, d.message, d.added_at::text
                 FROM downloads d JOIN release_groups r ON r.id = d.release_group_id JOIN artists a ON a.id = r.artist_id
                 ORDER BY d.id DESC LIMIT 50", None).await,
        "search_album" => match args["album_id"].as_i64() {
            Some(album) => crate::downloads::search_wanted(&s.db, true, None, Some(album))
                .await
                .map_err(|e| format!("{e:#}"))
                .map(|_| json!("Search finished; call wanted or downloads to see the outcome.")),
            None => Err("album_id is required".into()),
        },
        _ => custom_tool(s, name, args).await,
    };
    match out {
        Ok(v) => json!({ "content": [{ "type": "text", "text": v.to_string() }] }),
        Err(e) => json!({ "content": [{ "type": "text", "text": e }], "isError": true }),
    }
}

/// Runs a query (with an optional single bigint bind) and returns the rows as a JSON array.
async fn rows(s: &AppState, sql: &str, arg: Option<i64>) -> Result<Value, String> {
    let sql = format!("SELECT coalesce(json_agg(t), '[]'::json)::text FROM ({sql}) t");
    let mut q = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql));
    if let Some(a) = arg {
        q = q.bind(a);
    }
    let text = q.fetch_one(&s.db).await.map_err(|e| e.to_string())?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(text(&a, "missing"), Ok(None));
        assert_eq!(text(&a, "n"), Err("n must be text".into()));
    }

    #[test]
    fn edits_need_something_to_change() {
        assert!(changes(&json!({ "album_id": 1, "title": "x" }), &["title", "type"]).is_ok());
        assert_eq!(changes(&json!({ "album_id": 1, "name": "x", "title": null }), &["title", "type"]), Err("Give at least one of: title, type".into()));
    }
}
