//! Lidarr's API (`/api/v1`), so programs made for Lidarr (Prowlarr, dashboards, request apps) work with Zuppa.
//! This file has the key check, what the other files share, and the indexers Prowlarr pushes.
mod activity;
mod albums;
mod artists;
mod commands;
mod releases;
mod system;

use axum::{
    Json, Router,
    extract::{Path, Query, Request, State},
    http::{HeaderValue, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::{
    AppError, AppState,
    library::{library_path, set_setting, setting},
    mcp::{ToolError, sort_error},
};

const KEY: &str = "api.key";
/// Reported to Prowlarr, which wants Lidarr 1.0.2 or later.
const VERSION: &str = "2.0.0.0";
/// Zuppa has one music folder and one metadata profile; this is their id.
const ONLY: i64 = 1;

pub fn routes(state: AppState) -> Router<AppState> {
    let v1 = Router::new()
        .route("/indexer", get(list).post(add))
        .route("/indexer/schema", get(|| async { Json(json!([schema("Newznab"), schema("Torznab")])) }))
        // shortcut: answers OK without probing the feed; Prowlarr only checks the version header here.
        .route("/indexer/test", post(|| async { Json(json!({})) }))
        .route("/indexer/{id}", get(one).put(update).delete(remove))
        .merge(system::routes())
        .merge(artists::routes())
        .merge(albums::routes())
        .merge(releases::routes())
        .merge(activity::routes())
        .merge(commands::routes())
        .fallback(async || missing())
        .method_not_allowed_fallback(async || (StatusCode::METHOD_NOT_ALLOWED, Json(json!({ "message": "MethodNotAllowed" }))))
        .with_state(state.clone());
    // As the outer router's fallback, so that the layers (key first) see every request before `v1` looks at the path.
    let guarded = Router::new().fallback_service(v1).layer(middleware::from_fn(plain_path)).layer(middleware::from_fn_with_state(state, check_key));
    Router::new().route("/ping", get(async || Json(json!({ "status": "OK" })))).nest_service("/api/v1", guarded)
}

/// The API key, made on first use.
pub async fn key(db: &PgPool) -> sqlx::Result<String> {
    match setting(db, KEY).await? {
        Some(k) if !k.is_empty() => Ok(k),
        _ => regenerate(db).await,
    }
}

pub async fn regenerate(db: &PgPool) -> sqlx::Result<String> {
    let k = uuid::Uuid::new_v4().simple().to_string();
    set_setting(db, KEY, &k).await?;
    Ok(k)
}

/// Lets a request through only with the key, in `X-Api-Key` or `?apikey=`.
async fn check_key(State(s): State<AppState>, req: Request, next: Next) -> Result<Response, AppError> {
    let sent = match req.headers().get("x-api-key") {
        Some(v) => v.to_str().unwrap_or_default().to_owned(),
        None => Q::of(req.uri()).text("apikey").unwrap_or_default().to_owned(),
    };
    // Hashed, so that the time the comparison takes says nothing about the key.
    if sent.is_empty() || Sha256::digest(&sent) != Sha256::digest(key(&s.db).await?) {
        return Ok((StatusCode::UNAUTHORIZED, Json(json!({ "error": "Unauthorized" }))).into_response());
    }
    let mut res = next.run(req).await;
    res.headers_mut().insert("X-Application-Version", HeaderValue::from_static(VERSION));
    Ok(res)
}

/// Lidarr ignores letter case and a final slash in paths, and programs rely on it (`/rootFolder`, `/command/`).
async fn plain_path(mut req: Request, next: Next) -> Response {
    let uri = req.uri();
    let lower = uri.path().trim_end_matches('/').to_ascii_lowercase() + &uri.query().map(|q| format!("?{q}")).unwrap_or_default();
    if let Ok(uri) = lower.parse::<Uri>() {
        *req.uri_mut() = uri;
    }
    next.run(req).await
}

// ---- Shared by the files of this folder ----

/// Why a request isn't answered as asked; any other error is sorted by `fail`.
struct Fail(Response);

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        self.0
    }
}

impl<E: Into<anyhow::Error>> From<E> for Fail {
    fn from(e: E) -> Self {
        Fail(fail(e.into()))
    }
}

type Answer = Result<Response, Fail>;

/// A refusal in Lidarr's validation format.
fn bad(property: &str, message: impl Into<String>) -> Response {
    let error = json!({ "propertyName": property, "errorMessage": message.into(), "severity": "error" });
    (StatusCode::BAD_REQUEST, Json(json!([error]))).into_response()
}

fn missing() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({ "message": "NotFound" }))).into_response()
}

/// Outside and internal failures go to the log only: their text can hold an address with a key.
fn fail(e: anyhow::Error) -> Response {
    let (status, message) = match sort_error(e) {
        ToolError::Refused(m) => return bad("", m),
        ToolError::Upstream(m) => {
            tracing::warn!("Lidarr API: {m}");
            (StatusCode::SERVICE_UNAVAILABLE, "An indexer, download client or metadata source failed; see Zuppa's logs")
        }
        ToolError::Internal(m) => {
            tracing::error!("Lidarr API: {m}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal error; see Zuppa's logs")
        }
    };
    (status, Json(json!({ "message": message }))).into_response()
}

/// The query string; names ignore letter case, and lists may repeat a name or use commas.
struct Q(Vec<(String, String)>);

impl Q {
    fn of(uri: &Uri) -> Self {
        Q(Query::try_from_uri(uri).map(|q| q.0).unwrap_or_default())
    }

    fn text(&self, name: &str) -> Option<&str> {
        self.0.iter().find(|(k, v)| k.eq_ignore_ascii_case(name) && !v.is_empty()).map(|(_, v)| v.as_str())
    }

    fn list(&self, name: &str) -> Vec<&str> {
        self.0.iter().filter(|(k, _)| k.eq_ignore_ascii_case(name)).flat_map(|(_, v)| v.split(',')).filter(|v| !v.is_empty()).collect()
    }

    fn ids(&self, name: &str) -> Result<Vec<i64>, Fail> {
        self.list(name).into_iter().map(|v| v.parse().map_err(|_| Fail(bad(name, "Must be a number")))).collect()
    }

    fn id(&self, name: &str) -> Result<Option<i64>, Fail> {
        Ok(self.ids(name)?.first().copied())
    }

    fn flag(&self, name: &str, default: bool) -> Result<bool, Fail> {
        match self.text(name) {
            None => Ok(default),
            Some(v) => v.to_ascii_lowercase().parse().map_err(|_| Fail(bad(name, "Must be true or false"))),
        }
    }
}

impl<S: Sync> axum::extract::FromRequestParts<S> for Q {
    type Rejection = std::convert::Infallible;
    async fn from_request_parts(parts: &mut axum::http::request::Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Q::of(&parts.uri))
    }
}

/// A JSON body. Lidarr takes names in any letter case; here `AlbumsToMonitor` becomes `albumsToMonitor`.
struct Body(Value);

impl Body {
    fn parse(bytes: &[u8]) -> Result<Value, Fail> {
        fn camel(v: Value) -> Value {
            let key = |k: String| k.char_indices().map(|(i, c)| if i == 0 { c.to_ascii_lowercase() } else { c }).collect::<String>();
            match v {
                Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (key(k), camel(v))).collect()),
                Value::Array(a) => Value::Array(a.into_iter().map(camel).collect()),
                v => v,
            }
        }
        let v: Value = serde_json::from_slice(bytes).map_err(|e| Fail(bad("", format!("Not valid JSON: {e}"))))?;
        if v.is_object() { Ok(camel(v)) } else { Err(Fail(bad("", "The body must be a JSON object"))) }
    }
}

impl<S: Send + Sync> axum::extract::FromRequest<S> for Body {
    type Rejection = Fail;
    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = axum::body::Bytes::from_request(req, state).await.map_err(|e| Fail(e.into_response()))?;
        Body::parse(&bytes).map(Body)
    }
}

/// A true or false in a body; another type is refused, not read as the default.
fn flag(body: &Value, key: &str) -> Result<Option<bool>, Fail> {
    match &body[key] {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(*b)),
        _ => Err(Fail(bad(key, "Must be true or false"))),
    }
}

/// One of an enum's names in a body, which Lidarr also takes as their place in the list.
fn choice<'a>(body: &Value, key: &str, names: &[&'a str]) -> Result<Option<&'a str>, Fail> {
    let found = match &body[key] {
        Value::Null => return Ok(None),
        Value::String(s) => names.iter().find(|n| n.eq_ignore_ascii_case(s)),
        v => v.as_u64().and_then(|i| names.get(i as usize)),
    };
    found.copied().map(Some).ok_or_else(|| Fail(bad(key, format!("Must be one of: {}", names.join(", ")))))
}

/// A list of ids in a body.
fn id_list(body: &Value, key: &str) -> Result<Vec<i64>, Fail> {
    let wrong = || Fail(bad(key, "Must be a list of ids"));
    match &body[key] {
        Value::Null => Ok(vec![]),
        v => v.as_array().ok_or_else(wrong)?.iter().map(|i| i.as_i64().ok_or_else(wrong)).collect(),
    }
}

/// The tag ids of a body, all existing; None without a list.
async fn tag_ids(db: &PgPool, body: &Value) -> Result<Option<Vec<i64>>, Fail> {
    if body["tags"].is_null() {
        return Ok(None);
    }
    let mut ids = id_list(body, "tags")?;
    ids.sort_unstable();
    ids.dedup();
    let known: i64 = sqlx::query_scalar("SELECT count(*) FROM tags WHERE id = ANY($1)").bind(&ids).fetch_one(db).await?;
    if known != ids.len() as i64 {
        return Err(Fail(bad("tags", "No such tag")));
    }
    Ok(Some(ids))
}

/// A date or time in the query: RFC 3339, the same without a zone (UTC), or a day.
fn when(q: &Q, name: &str) -> Result<Option<DateTime<Utc>>, Fail> {
    let Some(text) = q.text(name) else { return Ok(None) };
    // An unescaped "+" of a zone arrives as a space.
    let text = text.replace(' ', "+");
    let parsed = DateTime::parse_from_rfc3339(&text)
        .map(|t| t.to_utc())
        .or_else(|_| text.parse::<chrono::NaiveDateTime>().map(|t| t.and_utc()))
        .or_else(|_| text.parse::<chrono::NaiveDate>().map(|d| d.and_time(chrono::NaiveTime::MIN).and_utc()));
    parsed.map(Some).map_err(|_| Fail(bad(name, "Must be a date")))
}

/// What a paged list was asked for.
struct Paging {
    page: i64,
    size: i64,
    key: String,
    descending: bool,
}

impl Paging {
    /// `keys` are the sort keys the list knows; it falls back to the first.
    fn new(q: &Q, keys: &[&str], descending: bool) -> Result<Self, Fail> {
        // Programs write "releaseDate" as well as "albums.releaseDate".
        let last = |k: &str| k.rsplit('.').next().unwrap_or_default().to_ascii_lowercase();
        let asked = last(q.text("sortKey").unwrap_or_default());
        let key = keys.iter().find(|k| last(k) == asked);
        Ok(Self {
            page: q.id("page")?.unwrap_or(1).clamp(1, 1_000_000),
            size: q.id("pageSize")?.unwrap_or(10).clamp(1, 1000),
            key: key.unwrap_or(&keys[0]).to_string(),
            descending: match q.text("sortDirection").unwrap_or_default().to_ascii_lowercase().as_str() {
                "ascending" | "asc" => false,
                "descending" | "desc" => true,
                _ => descending,
            },
        })
    }

    fn offset(&self) -> i64 {
        (self.page - 1) * self.size
    }

    fn answer(&self, total: i64, records: Vec<Value>) -> Response {
        let direction = if self.descending { "descending" } else { "ascending" };
        Json(json!({ "page": self.page, "pageSize": self.size, "sortKey": self.key, "sortDirection": direction, "totalRecords": total, "records": records }))
            .into_response()
    }
}

/// What Lidarr sets per artist and Zuppa has one of.
struct Fixed {
    root: String,
    /// The default quality profile.
    quality: i64,
}

impl Fixed {
    async fn load(db: &PgPool) -> sqlx::Result<Self> {
        Ok(Self { root: library_path(db).await?, quality: crate::settings::default_profile(db).await?.map_or(0, |p| p.0) })
    }

    /// Refuses a body that asks for another folder or profile; left out, null, empty and 0 mean Zuppa's own.
    fn check(&self, body: &Value) -> Result<(), Fail> {
        let folder = body["rootFolderPath"].as_str().unwrap_or_default();
        if !folder.is_empty() && folder.trim_end_matches('/') != self.root.trim_end_matches('/') {
            return Err(Fail(bad("RootFolderPath", format!("Zuppa has one music folder: {}", self.root))));
        }
        for (key, only) in [("qualityProfileId", self.quality), ("metadataProfileId", ONLY)] {
            if !body[key].is_null() && body[key] != 0 && body[key] != only {
                return Err(Fail(bad(key, format!("Zuppa uses one profile for everything, with id {only}"))));
            }
        }
        Ok(())
    }

    /// An artist's folder as Lidarr would name it; the rename template decides the real one.
    fn artist_path(&self, name: &str) -> String {
        format!("{}/{}", self.root.trim_end_matches('/'), name.replace('/', "+"))
    }
}

fn time(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

// ---- Indexers, pushed by Prowlarr ----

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
    let field = |n: &str| v["fields"].as_array().and_then(|f| f.iter().find(|f| f["name"] == n)).and_then(|f| f["value"].as_str()).unwrap_or_default();
    let name = v["name"].as_str().unwrap_or_default().trim();
    let base = field("baseUrl").trim().trim_end_matches('/');
    if name.is_empty() || base.is_empty() {
        return Err("name and baseUrl are required.".into());
    }
    let url = format!("{base}/{}", field("apiPath").trim().trim_start_matches('/'));
    let enabled = v["enableAutomaticSearch"].as_bool().unwrap_or(true) || v["enableInteractiveSearch"].as_bool().unwrap_or(false);
    Ok((name.to_owned(), url, field("apiKey").to_owned(), enabled))
}

/// Shown instead of an API key.
const HIDDEN: &str = "********";

/// The stored resource with its id and current tags, the API key masked the way Lidarr does (Prowlarr treats it as unchanged).
fn resource(id: i64, stored: &str, tags: &[i64]) -> Value {
    let mut v: Value = serde_json::from_str(stored).unwrap_or_else(|_| json!({}));
    v["id"] = json!(id);
    v["tags"] = json!(tags);
    if let Some(fields) = v["fields"].as_array_mut() {
        for f in fields.iter_mut().filter(|f| f["name"] == "apiKey") {
            f["value"] = json!(HIDDEN);
        }
    }
    v
}

/// The indexers Prowlarr pushed.
async fn pushed(db: &PgPool) -> sqlx::Result<Vec<(i64, Value)>> {
    let rows = crate::sources::torznab::IndexerRow::all(db).await?;
    Ok(rows.into_iter().filter_map(|r| Some((r.id, resource(r.id, r.prowlarr.as_deref()?, &r.tags)))).collect())
}

async fn list(State(s): State<AppState>) -> Result<Response, AppError> {
    Ok(Json(pushed(&s.db).await?.into_iter().map(|(_, v)| v).collect::<Vec<_>>()).into_response())
}

async fn one(State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    Ok(match pushed(&s.db).await?.into_iter().find(|(i, _)| *i == id) {
        Some((_, v)) => Json(v).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    })
}

/// Inserts (id 0) or updates a pushed indexer and returns it as stored.
async fn save(s: &AppState, id: i64, mut v: Value) -> Answer {
    // A program that read the indexer sends the hidden key back: keep the saved one.
    if let Some(field) = v["fields"].as_array_mut().and_then(|f| f.iter_mut().find(|f| f["name"] == "apiKey" && f["value"] == HIDDEN)) {
        let key: Option<String> = sqlx::query_scalar("SELECT api_key FROM indexers WHERE id = $1").bind(id).fetch_optional(&s.db).await?;
        field["value"] = json!(key.unwrap_or_default());
    }
    let (name, url, api_key, enabled) = match to_row(&v) {
        Ok(r) => r,
        Err(e) => return Ok(bad("", e)),
    };
    // Left out, the tags stay as they are.
    let tags = tag_ids(&s.db, &v).await?;
    v.as_object_mut().map(|o| o.remove("id"));
    let stored = v.to_string();
    let status = if id == 0 { StatusCode::CREATED } else { StatusCode::OK };
    let mut tx = s.db.begin().await?;
    let saved: Result<Option<i64>, _> = if id == 0 {
        sqlx::query_scalar("INSERT INTO indexers (name, url, api_key, enabled, prowlarr) VALUES ($1, $2, $3, $4, $5) RETURNING id")
            .bind(&name)
            .bind(&url)
            .bind(&api_key)
            .bind(enabled)
            .bind(&stored)
            .fetch_optional(&mut *tx)
            .await
    } else {
        sqlx::query_scalar(
            "UPDATE indexers SET name = $2, url = $3, api_key = $4, enabled = $5, prowlarr = $6
             WHERE id = $1 AND prowlarr IS NOT NULL RETURNING id",
        )
        .bind(id)
        .bind(&name)
        .bind(&url)
        .bind(&api_key)
        .bind(enabled)
        .bind(&stored)
        .fetch_optional(&mut *tx)
        .await
    };
    match saved {
        Ok(Some(id)) => {
            if let Some(tags) = &tags {
                crate::tags::set(&mut tx, crate::tags::On::Indexer, id, tags).await?;
            }
            let tags: Vec<i64> =
                sqlx::query_scalar("SELECT tag_id FROM indexer_tags WHERE indexer_id = $1 ORDER BY tag_id").bind(id).fetch_all(&mut *tx).await?;
            tx.commit().await?;
            tracing::info!("Prowlarr pushed indexer {name}");
            Ok((status, Json(resource(id, &stored, &tags))).into_response())
        }
        Ok(None) => Ok(StatusCode::NOT_FOUND.into_response()),
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => Ok(bad("Name", format!("Another indexer is named {name}."))),
        Err(e) => Err(e.into()),
    }
}

async fn add(State(s): State<AppState>, Json(v): Json<Value>) -> Answer {
    save(&s, 0, v).await
}

async fn update(State(s): State<AppState>, Path(id): Path<i64>, Json(v): Json<Value>) -> Answer {
    save(&s, id, v).await
}

async fn remove(State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    sqlx::query("DELETE FROM indexers WHERE id = $1 AND prowlarr IS NOT NULL").bind(id).execute(&s.db).await?;
    Ok(StatusCode::OK.into_response())
}

#[cfg(test)]
mod tests;
