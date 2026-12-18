//! Setup wizard steps after the admin account (step 1 lives in auth.rs).
use askama::Template;
use axum::{
    Form, Router,
    extract::State,
    response::Response,
    routing::get,
};
use serde::Deserialize;

use crate::{AppError, AppState, auth::User, render, sources::{qbittorrent::Qbit, torznab}};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/setup/qbittorrent", get(qbit_page).post(qbit_save))
        .route("/setup/indexer", get(indexer_page).post(indexer_save))
}

#[derive(Template)]
#[template(path = "setup_qbittorrent.html")]
struct QbitPage {
    user: Option<User>,
    url: String,
    username: String,
    /// A password is saved; a blank field keeps it.
    saved: bool,
    ok: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct QbitForm {
    url: String,
    username: String,
    password: String,
    action: String,
}

async fn qbit_page(user: User, State(s): State<AppState>) -> Result<Response, AppError> {
    let get = |k| crate::library::setting(&s.db, k);
    render(QbitPage {
        user: Some(user),
        url: get("qbittorrent.url").await?.unwrap_or_else(|| "http://qbittorrent:8080".into()),
        username: get("qbittorrent.username").await?.unwrap_or_else(|| "admin".into()),
        saved: get("qbittorrent.password").await?.is_some(),
        ok: None,
        error: None,
    })
}

/// "test" checks the login and stores nothing; "save" stores the values as given, untested.
async fn qbit_save(user: User, State(s): State<AppState>, Form(f): Form<QbitForm>) -> Result<Response, AppError> {
    let stored = crate::library::setting(&s.db, "qbittorrent.password").await?;
    let password = match (f.password.as_str(), &stored) {
        ("", Some(p)) => p.clone(),
        _ => f.password,
    };
    let (ok, error) = if f.action == "test" {
        let checked = match Qbit::login(&f.url, &f.username, &password).await {
            Ok(q) => q.version().await,
            Err(e) => Err(e),
        };
        match checked {
            Ok(v) => (Some(format!("Connected to qBittorrent {v}.")), None),
            Err(e) => (None, Some(format!("{e:#}"))),
        }
    } else {
        // shortcut: password stored in plain text, it must be sent to qBittorrent as is; encrypt at rest if the DB is shared.
        save(&s.db, &[
            ("qbittorrent.url", f.url.trim().trim_end_matches('/')),
            ("qbittorrent.username", &f.username),
            ("qbittorrent.password", &password),
        ])
        .await?;
        (Some("Saved.".into()), None)
    };
    let saved = stored.is_some() || (f.action == "save" && !password.is_empty());
    render(QbitPage { user: Some(user), url: f.url, username: f.username, saved, ok, error })
}

async fn save(db: &sqlx::PgPool, values: &[(&str, &str)]) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    for (key, value) in values {
        sqlx::query("INSERT INTO settings (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = $2")
            .bind(key)
            .bind(value)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

#[derive(Template)]
#[template(path = "setup_indexer.html")]
struct IndexerPage {
    user: Option<User>,
    url: String,
    /// An API key is saved; a blank field keeps it.
    saved: bool,
    ok: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct IndexerForm {
    url: String,
    api_key: String,
    action: String,
}

async fn indexer_page(user: User, State(s): State<AppState>) -> Result<Response, AppError> {
    let url = crate::library::setting(&s.db, "indexer.url").await?.unwrap_or_default();
    let saved = crate::library::setting(&s.db, "indexer.api_key").await?.is_some();
    render(IndexerPage { user: Some(user), url, saved, ok: None, error: None })
}

/// "test" checks the feed's capabilities and stores nothing; "save" stores the values as given, untested.
async fn indexer_save(user: User, State(s): State<AppState>, Form(f): Form<IndexerForm>) -> Result<Response, AppError> {
    let stored = crate::library::setting(&s.db, "indexer.api_key").await?;
    let api_key = match (f.api_key.trim(), &stored) {
        ("", Some(k)) => k.as_str(),
        (k, _) => k,
    };
    let (ok, error) = if f.action == "test" {
        match torznab::test(&f.url, api_key).await {
            Ok(()) => (Some("The indexer answered.".into()), None),
            Err(e) => (None, Some(format!("{e:#}"))),
        }
    } else {
        save(&s.db, &[("indexer.url", f.url.trim().trim_end_matches('/')), ("indexer.api_key", api_key)]).await?;
        (Some("Saved.".into()), None)
    };
    let saved = stored.is_some() || (f.action == "save" && !api_key.is_empty());
    render(IndexerPage { user: Some(user), url: f.url, saved, ok, error })
}
