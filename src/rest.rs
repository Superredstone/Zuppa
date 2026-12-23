//! REST API at `/api/zuppa/v1`, documented in `docs/APIs.md`. Every endpoint runs an MCP tool (`mcp::run`).
//! A published version only gets additions: anything that breaks a client needs a new version with its own table.
//! (`/api/v1` is Lidarr's API, in `api/`.)
use axum::{
    Json, Router,
    body::Bytes,
    extract::{
        Query, RawPathParams, State,
        rejection::{BytesRejection, RawPathParamsRejection},
    },
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{MethodFilter, get, on},
};
use serde_json::{Value, json};

use crate::{
    AppState,
    mcp::{self, ToolError},
};

struct Endpoint {
    method: &'static str,
    path: &'static str,
    /// The MCP tool it runs; its schema names the arguments.
    tool: &'static str,
    /// Answered on success.
    status: u16,
}

const V1: &[Endpoint] = &[
    Endpoint { method: "GET", path: "/artists", tool: "list_artists", status: 200 },
    Endpoint { method: "POST", path: "/artists", tool: "add_official_artist", status: 201 },
    Endpoint { method: "GET", path: "/artists/{artist_id}/albums", tool: "list_albums", status: 200 },
    Endpoint { method: "PUT", path: "/artists/{artist_id}/monitoring", tool: "monitor_artist", status: 200 },
    Endpoint { method: "POST", path: "/artists/{artist_id}/refresh", tool: "refresh_artist", status: 200 },
    Endpoint { method: "GET", path: "/artists/{artist_id}/photos", tool: "list_photos", status: 200 },
    Endpoint { method: "PUT", path: "/artists/{artist_id}/photo", tool: "set_photo", status: 200 },
    Endpoint { method: "POST", path: "/albums", tool: "add_official_album", status: 201 },
    Endpoint { method: "PUT", path: "/albums/{album_id}/monitoring", tool: "monitor_album", status: 200 },
    Endpoint { method: "GET", path: "/albums/{album_id}/files", tool: "list_files", status: 200 },
    Endpoint { method: "GET", path: "/albums/{album_id}/covers", tool: "list_covers", status: 200 },
    Endpoint { method: "PUT", path: "/albums/{album_id}/cover", tool: "set_cover", status: 200 },
    Endpoint { method: "POST", path: "/albums/{album_id}/search", tool: "search_album", status: 200 },
    Endpoint { method: "GET", path: "/albums/{album_id}/releases", tool: "list_releases", status: 200 },
    Endpoint { method: "POST", path: "/albums/{album_id}/releases/{release_id}/grab", tool: "grab_release", status: 200 },
    Endpoint { method: "GET", path: "/albums/{album_id}/songs", tool: "list_songs", status: 200 },
    Endpoint { method: "POST", path: "/albums/{album_id}/songs", tool: "add_custom_song", status: 201 },
    Endpoint { method: "PATCH", path: "/albums/{album_id}/songs/{disc}/{number}", tool: "edit_custom_song", status: 200 },
    Endpoint { method: "DELETE", path: "/albums/{album_id}/songs/{disc}/{number}", tool: "remove_custom_song", status: 200 },
    Endpoint { method: "POST", path: "/custom-artists", tool: "add_custom_artist", status: 201 },
    Endpoint { method: "PATCH", path: "/custom-artists/{artist_id}", tool: "edit_custom_artist", status: 200 },
    Endpoint { method: "DELETE", path: "/custom-artists/{artist_id}", tool: "remove_custom_artist", status: 200 },
    Endpoint { method: "POST", path: "/custom-artists/{artist_id}/link", tool: "link_custom_artist", status: 200 },
    Endpoint { method: "POST", path: "/custom-albums", tool: "add_custom_album", status: 201 },
    Endpoint { method: "PATCH", path: "/custom-albums/{album_id}", tool: "edit_custom_album", status: 200 },
    Endpoint { method: "DELETE", path: "/custom-albums/{album_id}", tool: "remove_custom_album", status: 200 },
    Endpoint { method: "GET", path: "/lookup/artists", tool: "find_official_artist", status: 200 },
    Endpoint { method: "GET", path: "/lookup/albums", tool: "find_official_album", status: 200 },
    Endpoint { method: "GET", path: "/wanted", tool: "wanted", status: 200 },
    Endpoint { method: "POST", path: "/wanted/search", tool: "search_wanted", status: 202 },
    Endpoint { method: "GET", path: "/calendar", tool: "calendar", status: 200 },
    Endpoint { method: "GET", path: "/downloads", tool: "downloads", status: 200 },
    Endpoint { method: "POST", path: "/downloads/{download_id}/retry", tool: "retry_download", status: 200 },
    Endpoint { method: "POST", path: "/downloads/{download_id}/import-preview", tool: "preview_import", status: 200 },
    Endpoint { method: "POST", path: "/downloads/{download_id}/import", tool: "import_download", status: 200 },
    Endpoint { method: "GET", path: "/external-torrents", tool: "list_external", status: 200 },
    Endpoint { method: "GET", path: "/external-torrents/{client_id}/{hash}/suggestions", tool: "suggest_external", status: 200 },
    Endpoint { method: "POST", path: "/external-torrents/{client_id}/{hash}/track", tool: "track_external", status: 200 },
    Endpoint { method: "GET", path: "/review", tool: "list_review", status: 200 },
    Endpoint { method: "POST", path: "/review/{file_id}", tool: "decide_review", status: 200 },
    Endpoint { method: "GET", path: "/rename-preview", tool: "preview_rename", status: 200 },
    Endpoint { method: "GET", path: "/root-folders", tool: "list_root_folders", status: 200 },
    Endpoint { method: "GET", path: "/quality-profiles", tool: "list_quality_profiles", status: 200 },
    Endpoint { method: "GET", path: "/metadata-profiles", tool: "list_metadata_profiles", status: 200 },
    Endpoint { method: "POST", path: "/library/scan", tool: "scan_library", status: 202 },
    Endpoint { method: "GET", path: "/logs", tool: "logs", status: 200 },
];

pub fn routes() -> Router<AppState> {
    let api = Router::new()
        .route("/", get(versions))
        .nest("/v1", version(V1))
        .fallback(async || error(StatusCode::NOT_FOUND, "not_found", "No such endpoint or API version"))
        .method_not_allowed_fallback(wrong_method);
    Router::new().nest("/api/zuppa", api).route("/api/zuppa/", get(versions).fallback(wrong_method))
}

fn version(endpoints: &'static [Endpoint]) -> Router<AppState> {
    let mut router = Router::new();
    for e in endpoints {
        let method = Method::from_bytes(e.method.as_bytes()).ok().and_then(|m| MethodFilter::try_from(m).ok()).expect("a known method");
        router = router.route(
            e.path,
            on(
                method,
                move |State(s): State<AppState>,
                      headers: HeaderMap,
                      path: Result<RawPathParams, RawPathParamsRejection>,
                      uri: Uri,
                      body: Result<Bytes, BytesRejection>| async move {
                    answer(&s, e, &headers, path, &uri, body).await.unwrap_or_else(|failed| failed)
                },
            ),
        );
    }
    router.method_not_allowed_fallback(wrong_method)
}

async fn wrong_method() -> Response {
    error(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", "This endpoint doesn't take this method")
}

async fn versions(State(s): State<AppState>, headers: HeaderMap) -> Response {
    match key(&s, &headers).await {
        Ok(_) => Json(json!({ "data": { "app_version": env!("CARGO_PKG_VERSION"), "versions": ["v1"], "latest": "v1" } })).into_response(),
        Err(failed) => failed,
    }
}

/// Whether the request's API key is read-only, or the answer refusing it.
async fn key(s: &AppState, headers: &HeaderMap) -> Result<bool, Response> {
    match mcp::authorized(s, headers, &mcp::API).await {
        Ok(Some(read_only)) => Ok(read_only),
        Ok(None) => {
            let refused = error(StatusCode::UNAUTHORIZED, "unauthorized", "Missing, unknown or expired API key");
            Err(([(header::WWW_AUTHENTICATE, "Bearer")], refused).into_response())
        }
        Err(e) => Err(failed("checking an API key", ToolError::Internal(e.to_string()))),
    }
}

async fn answer(
    s: &AppState,
    e: &'static Endpoint,
    headers: &HeaderMap,
    path: Result<RawPathParams, RawPathParamsRejection>,
    uri: &Uri,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, Response> {
    if !mcp::allowed(key(s, headers).await?, e.tool) {
        return Err(error(StatusCode::FORBIDDEN, "read_only", "This API key is read-only"));
    }
    let wrong = |m: String| error(StatusCode::BAD_REQUEST, "invalid_request", &m);
    let path: Vec<(String, String)> = path.map_err(|e| wrong(e.body_text()))?.iter().map(|(k, v)| (k.to_owned(), v.to_owned())).collect();
    let (query, body) = if e.method == "GET" {
        (Query::<Vec<(String, String)>>::try_from_uri(uri).map_err(|e| wrong(e.body_text()))?.0, Bytes::new())
    } else {
        (vec![], body.map_err(|e| wrong(e.body_text()))?)
    };
    let args = arguments(&schema(e.tool), &path, &query, &body).map_err(wrong)?;
    for (name, _) in &path {
        let sql = match name.as_str() {
            "artist_id" => "SELECT EXISTS (SELECT 1 FROM artists WHERE id = $1)",
            "album_id" => "SELECT EXISTS (SELECT 1 FROM release_groups WHERE id = $1)",
            "download_id" => "SELECT EXISTS (SELECT 1 FROM downloads WHERE id = $1)",
            "file_id" => "SELECT EXISTS (SELECT 1 FROM files WHERE id = $1)",
            _ => continue,
        };
        let found: Result<bool, _> = sqlx::query_scalar(sql).bind(args[name].as_i64()).fetch_one(&s.db).await;
        if !found.map_err(|err| failed(e.tool, ToolError::Internal(err.to_string())))? {
            return Err(error(StatusCode::NOT_FOUND, "not_found", &format!("Nothing has this {name}")));
        }
    }
    // Spawned so that a client hanging up can't stop it halfway.
    let state = s.clone();
    let done = tokio::spawn(async move { mcp::run(&state, e.tool, &args).await }).await;
    let data = done.unwrap_or_else(|err| Err(ToolError::Internal(err.to_string()))).map_err(|err| failed(e.tool, err))?;
    Ok((StatusCode::from_u16(e.status).expect("a valid status"), Json(json!({ "data": data }))).into_response())
}

/// A tool's input schema.
fn schema(tool: &str) -> Value {
    let Value::Array(tools) = mcp::tools() else { unreachable!("tools() is an array") };
    tools.into_iter().find(|t| t["name"] == tool).map(|mut t| t["inputSchema"].take()).unwrap_or_default()
}

/// The tool's arguments: the JSON body, then the query, then the path, each winning over the one before.
fn arguments(schema: &Value, path: &[(String, String)], query: &[(String, String)], body: &[u8]) -> Result<Value, String> {
    let mut args = if body.is_empty() { json!({}) } else { serde_json::from_slice(body).map_err(|e| format!("The body isn't valid JSON: {e}"))? };
    let all = args.as_object_mut().ok_or("The body must be a JSON object")?;
    for (name, text) in query.iter().chain(path) {
        let value = if schema["properties"][name]["type"] == "integer" {
            json!(text.parse::<i64>().map_err(|_| format!("{name} must be a whole number"))?)
        } else {
            json!(text)
        };
        all.insert(name.clone(), value);
    }
    Ok(args)
}

/// What the client sees of a failure. Only refusals are explained: other texts can hold addresses with keys.
fn failure(e: ToolError) -> (StatusCode, &'static str, String) {
    match e {
        ToolError::Refused(m) => (StatusCode::BAD_REQUEST, "invalid_request", m),
        ToolError::Upstream(_) => (StatusCode::BAD_GATEWAY, "upstream", "An indexer, download client or metadata source failed; see Zuppa's logs".into()),
        ToolError::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal", "Something went wrong; see Zuppa's logs".into()),
    }
}

/// Logs a failure that is only hinted at in the answer.
fn failed(what: &str, e: ToolError) -> Response {
    if !matches!(e, ToolError::Refused(_)) {
        tracing::warn!("API {what}: {e}");
    }
    let (status, code, message) = failure(e);
    error(status, code, &message)
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(json!({ "error": { "code": code, "message": message } }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names in a path's braces.
    fn names(path: &str) -> Vec<&str> {
        path.split('/').filter_map(|p| p.strip_prefix('{')?.strip_suffix('}')).collect()
    }

    #[test]
    fn every_tool_has_one_route() {
        let tools = mcp::tools();
        let mut tools: Vec<_> = tools.as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        let mut routed: Vec<_> = V1.iter().map(|e| e.tool).collect();
        tools.sort();
        routed.sort();
        assert_eq!(routed, tools);
    }

    #[test]
    fn path_arguments_exist() {
        for e in V1 {
            for name in names(e.path) {
                assert!(schema(e.tool)["properties"].get(name).is_some(), "{} has no argument {name}", e.tool);
            }
        }
    }

    #[test]
    fn v1_contract_is_unchanged() {
        let now: Vec<Value> = V1
            .iter()
            .map(|e| {
                let mut schema = schema(e.tool);
                for p in schema["properties"].as_object_mut().unwrap().values_mut() {
                    p.as_object_mut().unwrap().remove("description");
                }
                json!({ "method": e.method, "path": e.path, "tool": e.tool, "status": e.status, "arguments": schema })
            })
            .collect();
        if std::env::var_os("ZUPPA_WRITE_SNAPSHOT").is_some() {
            let file = concat!(env!("CARGO_MANIFEST_DIR"), "/src/rest_v1.json");
            std::fs::write(file, serde_json::to_string_pretty(&now).unwrap() + "\n").unwrap();
            return;
        }
        let published: Vec<Value> = serde_json::from_str(include_str!("rest_v1.json")).unwrap();
        assert_eq!(now, published, "v1 is published: only additions are allowed, anything else needs v2");
    }

    #[test]
    fn reference_lists_every_route() {
        let docs = include_str!("../docs/APIs.md");
        for e in V1 {
            assert!(docs.contains(&format!("`{} {}`", e.method, e.path)), "docs/APIs.md lacks {} {}", e.method, e.path);
        }
    }

    #[test]
    fn arguments_are_merged() {
        let schema = json!({ "properties": { "album_id": { "type": "integer" }, "offset": { "type": "integer" }, "query": { "type": "string" } } });
        let p = [("album_id".to_owned(), "7".to_owned())];
        let q = |k: &str, v: &str| [(k.to_owned(), v.to_owned())];
        assert_eq!(arguments(&schema, &p, &[], br#"{"album_id": 9, "x": true}"#), Ok(json!({ "album_id": 7, "x": true })));
        assert_eq!(arguments(&schema, &p, &[], b""), Ok(json!({ "album_id": 7 })));
        assert_eq!(arguments(&schema, &[], &q("offset", "50"), b""), Ok(json!({ "offset": 50 })));
        assert_eq!(arguments(&schema, &[], &q("query", "1999"), b""), Ok(json!({ "query": "1999" })));
        assert_eq!(arguments(&schema, &[], &q("offset", "x"), b""), Err("offset must be a whole number".into()));
        assert!(arguments(&schema, &p, &[], b"[1]").is_err() && arguments(&schema, &p, &[], b"{").is_err());
    }

    #[test]
    fn errors_have_status_and_code() {
        let secret = || "http://x/?apikey=s3cret".to_owned();
        assert_eq!(failure(ToolError::Refused("No room".into())), (StatusCode::BAD_REQUEST, "invalid_request", "No room".into()));
        for (e, status, code) in [
            (ToolError::Upstream(secret()), StatusCode::BAD_GATEWAY, "upstream"),
            (ToolError::Internal(secret()), StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        ] {
            let (s, c, message) = failure(e);
            assert_eq!((s, c), (status, code));
            assert!(!message.contains("s3cret"));
        }
    }
}
