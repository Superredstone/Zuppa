//! Setup wizard steps after the admin account (step 1 lives in auth.rs).
use askama::Template;
use axum::{
    Form, Router,
    extract::State,
    response::{IntoResponse, Redirect, Response},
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
    error: Option<String>,
}

#[derive(Deserialize)]
struct QbitForm {
    url: String,
    username: String,
    password: String,
}

async fn qbit_page(user: User) -> Result<Response, AppError> {
    render(QbitPage {
        user: Some(user),
        url: "http://qbittorrent:8080".into(),
        username: "admin".into(),
        error: None,
    })
}

/// Saves only after a successful login, so a broken connection is never stored.
async fn qbit_save(
    user: User,
    State(s): State<AppState>,
    Form(f): Form<QbitForm>,
) -> Result<Response, AppError> {
    let checked = match Qbit::login(&f.url, &f.username, &f.password).await {
        Ok(q) => q.version().await,
        Err(e) => Err(e),
    };
    if let Err(e) = checked {
        return render(QbitPage { user: Some(user), url: f.url, username: f.username, error: Some(format!("{e:#}")) });
    }

    // shortcut: password stored in plain text, it must be sent to qBittorrent as is; encrypt at rest if the DB is shared.
    let mut tx = s.db.begin().await?;
    for (key, value) in [
        ("qbittorrent.url", f.url.trim().trim_end_matches('/')),
        ("qbittorrent.username", &f.username),
        ("qbittorrent.password", &f.password),
    ] {
        sqlx::query("INSERT INTO settings (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = $2")
            .bind(key)
            .bind(value)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(Redirect::to("/").into_response())
}

#[derive(Template)]
#[template(path = "setup_indexer.html")]
struct IndexerPage {
    user: Option<User>,
    url: String,
    error: Option<String>,
}

#[derive(Deserialize)]
struct IndexerForm {
    url: String,
    api_key: String,
}

async fn indexer_page(user: User, State(s): State<AppState>) -> Result<Response, AppError> {
    let url = crate::library::setting(&s.db, "indexer.url").await?.unwrap_or_default();
    render(IndexerPage { user: Some(user), url, error: None })
}

/// Saves only after the feed answers its capabilities, so a broken indexer is never stored.
async fn indexer_save(user: User, State(s): State<AppState>, Form(f): Form<IndexerForm>) -> Result<Response, AppError> {
    let api_key = f.api_key.trim();
    if let Err(e) = torznab::test(&f.url, api_key).await {
        return render(IndexerPage { user: Some(user), url: f.url, error: Some(format!("{e:#}")) });
    }
    let mut tx = s.db.begin().await?;
    for (key, value) in [("indexer.url", f.url.trim().trim_end_matches('/')), ("indexer.api_key", api_key)] {
        sqlx::query("INSERT INTO settings (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = $2")
            .bind(key)
            .bind(value)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(Redirect::to("/").into_response())
}
