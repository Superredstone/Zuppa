//! Setup wizard steps after the admin account (step 1 lives in auth.rs).
use askama::Template;
use axum::{
    Form, Router,
    extract::State,
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use serde::Deserialize;

use crate::{AppError, AppState, auth::User, render, sources::qbittorrent::Qbit};

pub fn routes() -> Router<AppState> {
    Router::new().route("/setup/qbittorrent", get(qbit_page).post(qbit_save))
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
