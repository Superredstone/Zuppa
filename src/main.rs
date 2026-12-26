mod api;
mod auth;
mod calendar;
mod custom;
mod downloads;
mod external;
mod from_link;
mod jobs;
mod library;
mod logs;
mod mcp;
mod metadata;
mod notify;
mod profiles;
mod rest;
mod retag;
mod root_folders;
mod settings;
mod setup;
mod similar;
mod sources;
mod suggestions;
mod tags;
mod theme;
mod upload;
mod version;
mod wanted;
mod watch;

use askama::Template;
use axum::{
    Router,
    extract::State,
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    routing::get,
};
use sqlx::PgPool;

#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    use tracing_subscriber::prelude::*;
    let (log_layer, log_rx) = logs::layer();
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "zuppa=info,tower_http=info".into()))
        .with(tracing_subscriber::fmt::layer())
        .with(log_layer)
        .init();

    let db = PgPool::connect(&std::env::var("DATABASE_URL")?).await?;
    sqlx::migrate!().run(&db).await?;
    logs::start(db.clone(), log_rx);
    // LIBRARY_PATH (the first root folder) wins over the path saved on the settings page.
    if let Ok(path) = std::env::var("LIBRARY_PATH")
        && !path.trim().is_empty()
    {
        library::set_library_path(&db, &path).await.map_err(|e| e.context("LIBRARY_PATH"))?;
    }
    library::ensure_root(&db).await?;
    // Set env vars win over the setup pages, so containers can be configured up front; not connection-tested.
    // TORZNAB_URL (plus optional TORZNAB_API_KEY) adds or updates an indexer named "Indexer".
    if let Ok(url) = std::env::var("TORZNAB_URL") {
        sqlx::query(
            "INSERT INTO indexers (name, url, api_key) VALUES ('Indexer', $1, $2)
             ON CONFLICT (name) DO UPDATE SET url = $1, api_key = $2",
        )
        .bind(url.trim().trim_end_matches('/'))
        .bind(std::env::var("TORZNAB_API_KEY").unwrap_or_default())
        .execute(&db)
        .await?;
    }
    // <PREFIX>_URL (plus optional _USERNAME/_PASSWORD) adds or updates a download client with that name.
    for (prefix, kind, name) in [("QBITTORRENT", "qbittorrent", "qBittorrent"), ("SLSKD", "slskd", "slskd")] {
        let Ok(url) = std::env::var(format!("{prefix}_URL")) else { continue };
        let env = |k| std::env::var(format!("{prefix}_{k}")).unwrap_or_default();
        sqlx::query(
            "INSERT INTO download_clients (kind, name, url, username, password) VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (name) DO UPDATE SET kind = $1, url = $3, username = $4, password = $5",
        )
        .bind(kind)
        .bind(name)
        .bind(url.trim().trim_end_matches('/'))
        .bind(env("USERNAME"))
        .bind(env("PASSWORD"))
        .execute(&db)
        .await?;
    }
    jobs::start(db.clone()).await?;
    downloads::start(db.clone());
    version::start(db.clone());
    library::start_refresh(db.clone());
    library::fill_tracklists(db.clone());
    library::write_images(db.clone());
    watch::start(db.clone());
    suggestions::start(db.clone());

    let state = AppState { db };
    let app = Router::new()
        .route("/", get(dashboard))
        .route("/health", get(health))
        .merge(auth::routes())
        .merge(setup::routes())
        .merge(settings::routes())
        .merge(profiles::routes())
        .merge(root_folders::routes())
        .merge(library::routes())
        .merge(from_link::routes())
        .merge(retag::routes())
        .merge(tags::routes())
        .merge(theme::routes(theme::folder()))
        .merge(custom::routes())
        .merge(downloads::routes())
        .merge(external::routes())
        .merge(upload::routes())
        .merge(notify::routes())
        .merge(logs::routes())
        .merge(wanted::routes())
        .merge(calendar::routes())
        .merge(suggestions::routes())
        .merge(version::routes())
        .merge(mcp::routes())
        .merge(api::routes(state.clone()))
        .merge(rest::routes())
        .nest_service("/static", tower_http::services::ServeDir::new("static"))
        .layer(header(axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff"))
        .layer(header(axum::http::header::X_FRAME_OPTIONS, "DENY"))
        .layer(header(axum::http::header::CONTENT_SECURITY_POLICY, "frame-ancestors 'none'"))
        // Paths only: a query string can hold an API key or a calendar token.
        .layer(
            tower_http::trace::TraceLayer::new_for_http()
                .make_span_with(|r: &axum::extract::Request| tracing::debug_span!("request", method = %r.method(), path = r.uri().path())),
        )
        .with_state(state);

    let bind = std::env::var("BIND").unwrap_or_else(|_| "0.0.0.0:8080".into());
    tracing::info!("listening on {bind}");
    axum::serve(tokio::net::TcpListener::bind(bind).await?, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await?;
    Ok(())
}

#[derive(Template)]
#[template(path = "dashboard.html")]
struct Dashboard {
    user: Option<auth::User>,
    imported: i64,
    /// (icon, label, value, link)
    tiles: Vec<(&'static str, &'static str, String, &'static str)>,
    /// What waits for the user: (icon, label, count, link, Bulma color)
    todo: Vec<(&'static str, &'static str, i64, &'static str, &'static str)>,
    recent: Vec<downloads::RecentImport>,
    upcoming: Vec<calendar::Item>,
}

#[derive(sqlx::FromRow)]
struct Stats {
    artists: i64,
    albums: i64,
    monitored: i64,
    files: i64,
    bytes: i64,
    matched: i64,
    to_review: i64,
    to_check: i64,
    upgrades: i64,
    imported: i64,
}

async fn dashboard(user: auth::User, State(s): State<AppState>) -> Result<Response, AppError> {
    let stats: Stats = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT (SELECT count(*) FROM artists) AS artists,
                (SELECT count(*) FROM release_groups) AS albums,
                (SELECT count(*) FROM release_groups WHERE monitored) AS monitored,
                (SELECT count(*) FROM files) AS files,
                (SELECT coalesce(sum(size), 0)::BIGINT FROM files) AS bytes,
                (SELECT count(*) FROM files WHERE release_group_id IS NOT NULL) AS matched,
                (SELECT count(*) FROM files WHERE (release_group_id IS NOT NULL AND match_confidence < $1) OR (release_group_id IS NULL AND NOT ignored)) AS to_review,
                (SELECT count(*) FROM downloads d WHERE {}) AS to_check,
                (SELECT count(*) FROM downloads WHERE state = 'upgrade') AS upgrades,
                (SELECT count(*) FROM downloads WHERE state = 'imported') AS imported",
        downloads::NEEDS_CHECK
    )))
    .bind(library::review_below(&s.db).await?)
    .fetch_one(&s.db)
    .await?;
    let to_rename = library::plan(&s.db, library::Scope::default()).await?.2.len() as i64;
    let tiles = vec![
        ("fa-users", "Artists", stats.artists.to_string(), "/artists"),
        ("fa-compact-disc", "Albums", stats.albums.to_string(), "/artists"),
        ("fa-eye", "Monitored", stats.monitored.to_string(), "/artists"),
        ("fa-music", "Files", stats.files.to_string(), "/library"),
        ("fa-hard-drive", "Library size", downloads::human_bytes(stats.bytes), "/library"),
        ("fa-link", "Matched files", stats.matched.to_string(), "/library"),
    ];
    let mut todo = vec![
        ("fa-pen-to-square", "Files to rename", to_rename, "/library/preview", "is-info"),
        ("fa-list-check", "Files to review", stats.to_review, "/library/review", "is-warning"),
        ("fa-arrow-up", "Upgrades to confirm", stats.upgrades, "/downloads", "is-success"),
        ("fa-triangle-exclamation", "Downloads to check", stats.to_check, "/downloads", "is-danger"),
        ("fa-magnifying-glass", "Wanted albums", wanted::missing(&s.db).await?, "/wanted", "is-primary"),
    ];
    todo.retain(|t| t.2 > 0);
    let recent = downloads::recent_imports(&s.db, 6).await?;
    let upcoming = calendar::soon(&s.db, 6).await?;
    render(Dashboard { user: Some(user), imported: stats.imported, tiles, todo, recent, upcoming })
}

async fn health(State(s): State<AppState>) -> Result<&'static str, AppError> {
    sqlx::query("SELECT 1").execute(&s.db).await?;
    Ok("ok")
}

pub fn render(t: impl Template) -> Result<Response, AppError> {
    Ok(Html(t.render()?).into_response())
}

pub struct AppError(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        tracing::error!("{:#}", self.0);
        (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response()
    }
}

fn header(name: axum::http::HeaderName, value: &'static str) -> tower_http::set_header::SetResponseHeaderLayer<axum::http::HeaderValue> {
    tower_http::set_header::SetResponseHeaderLayer::if_not_present(name, axum::http::HeaderValue::from_static(value))
}

#[cfg(test)]
mod tests {
    #[test]
    fn confirmations_name_their_action() {
        for file in std::fs::read_dir("templates").unwrap() {
            let path = file.unwrap().path();
            let html = std::fs::read_to_string(&path).unwrap();
            let asks = html.matches(r#"hx-confirm=""#).count() + html.matches(r#"data-confirm=""#).count();
            assert_eq!(asks, html.matches(r#"data-confirm-ok=""#).count(), "{}: a confirmation without data-confirm-ok", path.display());
        }
    }

    #[test]
    fn dialogs_are_accessible() {
        for file in std::fs::read_dir("templates").unwrap() {
            let path = file.unwrap().path();
            let html = std::fs::read_to_string(&path).unwrap();
            for (at, _) in html.match_indices("<div ") {
                let tag = html[at..].lines().next().unwrap();
                if !tag.contains(r#"class="modal""#) && !tag.contains(r#"class="modal is-active""#) && !tag.contains(r#"class="modal{%"#) {
                    continue;
                }
                assert!(tag.contains(r#"role="dialog" aria-modal="true""#), "{}: {tag}", path.display());
                let title = tag.split_once(r#"aria-labelledby=""#).and_then(|(_, t)| t.split_once('"')).unwrap().0;
                assert!(html.contains(&format!(r#"class="modal-card-title" id="{title}""#)), "{}: no {title}", path.display());
            }
        }
    }
}
