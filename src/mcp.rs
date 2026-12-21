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

use crate::{AppError, AppState, auth::User, render};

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
    json!([
        { "name": "list_artists", "description": "Artists in Zuppa with album, monitored and wanted counts.", "inputSchema": none },
        { "name": "list_albums", "description": "An artist's albums: id, title, type, release date, monitored, file count.", "inputSchema": id("artist_id", "Artist id from list_artists") },
        { "name": "wanted", "description": "Monitored, released albums with no files yet.", "inputSchema": none },
        { "name": "downloads", "description": "The 50 most recent downloads with their state and message.", "inputSchema": none },
        { "name": "search_album", "description": "Search indexers for an album now and send the best result to a download client.", "inputSchema": id("album_id", "Album id from list_albums or wanted") },
    ])
}

/// Runs a tool; failures come back as `isError` results so the model sees them.
async fn call(s: &AppState, name: &str, args: &Value) -> Value {
    let out = match name {
        "list_artists" => rows(s, "SELECT a.id, a.name, count(r.id) AS albums, count(r.id) FILTER (WHERE r.monitored) AS monitored,
                   count(r.id) FILTER (WHERE r.monitored AND NOT EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id)) AS wanted
                 FROM artists a LEFT JOIN release_groups r ON r.artist_id = a.id GROUP BY a.id ORDER BY a.sort_name", None).await,
        "list_albums" => match args["artist_id"].as_i64() {
            Some(a) => rows(s, "SELECT r.id, r.title, r.primary_type, r.first_release_date, r.monitored,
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
        _ => Err(format!("Unknown tool: {name}")),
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
    #[test]
    fn tools_have_schemas() {
        for t in super::tools().as_array().unwrap() {
            assert_eq!(t["inputSchema"]["type"], "object", "{}", t["name"]);
        }
    }
}
