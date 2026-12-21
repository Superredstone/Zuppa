//! Lidarr-compatible API (`/api/v1`) so Prowlarr can push its indexers here as a "Lidarr" app.
//! Only the calls Prowlarr's Lidarr sync makes are implemented.
use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::{HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};

use crate::{AppError, AppState, library::{set_setting, setting}};

const KEY: &str = "api.key";
/// Reported to Prowlarr, which wants Lidarr 1.0.2 or later.
const VERSION: &str = "2.0.0.0";

pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/api/v1/system/status", get(|| async { Json(json!({ "appName": "Zuppa", "version": VERSION })) }))
        .route("/api/v1/indexer", get(list).post(add))
        .route("/api/v1/indexer/schema", get(|| async { Json(json!([schema("Newznab"), schema("Torznab")])) }))
        // shortcut: answers OK without probing the feed; Prowlarr only checks the version header here.
        .route("/api/v1/indexer/test", post(|| async { Json(json!({})) }))
        .route("/api/v1/indexer/{id}", get(one).put(update).delete(remove))
        .route_layer(middleware::from_fn_with_state(state, check_key))
}

/// The API key, made on first use.
pub async fn key(db: &sqlx::PgPool) -> sqlx::Result<String> {
    match setting(db, KEY).await? {
        Some(k) if !k.is_empty() => Ok(k),
        _ => regenerate(db).await,
    }
}

pub async fn regenerate(db: &sqlx::PgPool) -> sqlx::Result<String> {
    let k = uuid::Uuid::new_v4().simple().to_string();
    set_setting(db, KEY, &k).await?;
    Ok(k)
}

async fn check_key(State(s): State<AppState>, req: Request, next: Next) -> Result<Response, AppError> {
    let sent = req.headers().get("x-api-key").and_then(|v| v.to_str().ok()).unwrap_or_default();
    if sent.is_empty() || sent != key(&s.db).await? {
        return Ok((StatusCode::UNAUTHORIZED, "Invalid API key").into_response());
    }
    let mut res = next.run(req).await;
    res.headers_mut().insert("X-Application-Version", HeaderValue::from_static(VERSION));
    Ok(res)
}

fn schema(implementation: &str) -> Value {
    let field = |name: &str, value: Value| json!({ "name": name, "value": value });
    json!({
        "id": 0, "name": "", "implementation": implementation, "implementationName": implementation,
        "configContract": format!("{implementation}Settings"),
        "enableRss": true, "enableAutomaticSearch": true, "enableInteractiveSearch": true, "priority": 25, "tags": [],
        "fields": [
            field("baseUrl", json!("")), field("apiPath", json!("/api")), field("apiKey", json!("")),
            field("categories", json!([3000, 3010, 3030, 3040])), field("minimumSeeders", json!(1)),
            field("seedCriteria.seedRatio", Value::Null), field("seedCriteria.seedTime", Value::Null),
            field("seedCriteria.discographySeedTime", Value::Null),
            field("rejectBlocklistedTorrentHashesWhileGrabbing", json!(false)),
            field("earlyReleaseLimit", Value::Null), field("additionalParameters", Value::Null),
        ],
    })
}

/// (name, Torznab URL, API key, enabled) from a Lidarr indexer resource.
fn to_row(v: &Value) -> Result<(String, String, String, bool), String> {
    if v["implementation"] != "Torznab" {
        return Err("Zuppa only takes Torznab (torrent) indexers.".into());
    }
    let field = |n: &str| {
        v["fields"].as_array().and_then(|f| f.iter().find(|f| f["name"] == n)).and_then(|f| f["value"].as_str()).unwrap_or_default()
    };
    let name = v["name"].as_str().unwrap_or_default().trim();
    let base = field("baseUrl").trim().trim_end_matches('/');
    if name.is_empty() || base.is_empty() {
        return Err("name and baseUrl are required.".into());
    }
    let url = format!("{base}/{}", field("apiPath").trim().trim_start_matches('/'));
    let enabled = v["enableAutomaticSearch"].as_bool().unwrap_or(true) || v["enableInteractiveSearch"].as_bool().unwrap_or(false);
    Ok((name.to_owned(), url, field("apiKey").to_owned(), enabled))
}

/// The stored resource with its id, the API key masked the way Lidarr does (Prowlarr treats it as unchanged).
fn resource(id: i64, stored: &str) -> Value {
    let mut v: Value = serde_json::from_str(stored).unwrap_or_else(|_| json!({}));
    v["id"] = json!(id);
    if let Some(fields) = v["fields"].as_array_mut() {
        for f in fields.iter_mut().filter(|f| f["name"] == "apiKey") {
            f["value"] = json!("********");
        }
    }
    v
}

fn bad(msg: impl Into<String>) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!([{ "propertyName": "", "errorMessage": msg.into() }]))).into_response()
}

async fn list(State(s): State<AppState>) -> Result<Response, AppError> {
    let rows: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, prowlarr FROM indexers WHERE prowlarr IS NOT NULL ORDER BY id").fetch_all(&s.db).await?;
    Ok(Json(rows.iter().map(|(id, p)| resource(*id, p)).collect::<Vec<_>>()).into_response())
}

async fn one(State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let row: Option<String> = sqlx::query_scalar("SELECT prowlarr FROM indexers WHERE id = $1 AND prowlarr IS NOT NULL")
        .bind(id)
        .fetch_optional(&s.db)
        .await?;
    Ok(match row {
        Some(p) => Json(resource(id, &p)).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    })
}

/// Inserts (id 0) or updates a pushed indexer and returns it as stored.
async fn save(s: &AppState, id: i64, mut v: Value) -> Result<Response, AppError> {
    let (name, url, api_key, enabled) = match to_row(&v) {
        Ok(r) => r,
        Err(e) => return Ok(bad(e)),
    };
    v.as_object_mut().map(|o| o.remove("id"));
    let stored = v.to_string();
    let status = if id == 0 { StatusCode::CREATED } else { StatusCode::OK };
    let saved: Result<Option<i64>, _> = if id == 0 {
        sqlx::query_scalar("INSERT INTO indexers (name, url, api_key, enabled, prowlarr) VALUES ($1, $2, $3, $4, $5) RETURNING id")
            .bind(&name).bind(&url).bind(&api_key).bind(enabled).bind(&stored)
            .fetch_optional(&s.db).await
    } else {
        sqlx::query_scalar(
            "UPDATE indexers SET name = $2, url = $3, api_key = $4, enabled = $5, prowlarr = $6
             WHERE id = $1 AND prowlarr IS NOT NULL RETURNING id",
        )
        .bind(id).bind(&name).bind(&url).bind(&api_key).bind(enabled).bind(&stored)
        .fetch_optional(&s.db).await
    };
    match saved {
        Ok(Some(id)) => {
            tracing::info!("Prowlarr pushed indexer {name}");
            Ok((status, Json(resource(id, &stored))).into_response())
        }
        Ok(None) => Ok(StatusCode::NOT_FOUND.into_response()),
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => Ok(bad(format!("Another indexer is named {name}."))),
        Err(e) => Err(e.into()),
    }
}

async fn add(State(s): State<AppState>, Json(v): Json<Value>) -> Result<Response, AppError> {
    save(&s, 0, v).await
}

async fn update(State(s): State<AppState>, Path(id): Path<i64>, Json(v): Json<Value>) -> Result<Response, AppError> {
    save(&s, id, v).await
}

async fn remove(State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    sqlx::query("DELETE FROM indexers WHERE id = $1 AND prowlarr IS NOT NULL").bind(id).execute(&s.db).await?;
    Ok(StatusCode::OK.into_response())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn to_row_reads_prowlarr_fields() {
        let mut v = super::schema("Torznab");
        v["name"] = json!("Nyaa (Prowlarr)");
        v["fields"][0]["value"] = json!("http://prowlarr:9696/3/");
        v["fields"][2]["value"] = json!("k");
        assert_eq!(super::to_row(&v), Ok(("Nyaa (Prowlarr)".into(), "http://prowlarr:9696/3/api".into(), "k".into(), true)));
        assert!(super::to_row(&super::schema("Newznab")).is_err());
        let r = super::resource(7, &v.to_string());
        assert_eq!((r["id"].clone(), r["fields"][2]["value"].clone()), (json!(7), json!("********")));
    }
}
