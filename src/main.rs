mod auth;
mod downloads;
mod jobs;
mod library;
mod metadata;
mod settings;
mod setup;
mod sources;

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
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "zuppa=info,tower_http=info".into()),
        )
        .init();

    let db = PgPool::connect(&std::env::var("DATABASE_URL")?).await?;
    sqlx::migrate!().run(&db).await?;
    library::ensure_root(&db).await?;
    // Set env vars win over the setup pages, so containers can be configured up front; not connection-tested.
    for (var, key) in [
        ("TORZNAB_URL", "indexer.url"),
        ("TORZNAB_API_KEY", "indexer.api_key"),
    ] {
        if let Ok(v) = std::env::var(var) {
            let v = if key.ends_with(".url") { v.trim().trim_end_matches('/') } else { &v };
            library::set_setting(&db, key, v).await?;
        }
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

    let app = Router::new()
        .route("/", get(dashboard))
        .route("/health", get(health))
        .merge(auth::routes())
        .merge(setup::routes())
        .merge(settings::routes())
        .merge(library::routes())
        .merge(downloads::routes())
        .nest_service("/static", tower_http::services::ServeDir::new("static"))
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .with_state(AppState { db });

    let bind = std::env::var("BIND").unwrap_or_else(|_| "0.0.0.0:8080".into());
    tracing::info!("listening on {bind}");
    axum::serve(tokio::net::TcpListener::bind(bind).await?, app).await?;
    Ok(())
}

#[derive(Template)]
#[template(path = "dashboard.html")]
struct Dashboard {
    user: Option<auth::User>,
}

async fn dashboard(user: auth::User) -> Result<Response, AppError> {
    render(Dashboard { user: Some(user) })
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
