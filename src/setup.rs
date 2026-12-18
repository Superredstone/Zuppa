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
    /// Prowlarr indexers as (id, name, used); empty for other Torznab feeds.
    indexers: Vec<(i64, String, bool)>,
    ok: Option<String>,
    error: Option<String>,
}

struct IndexerForm {
    url: String,
    api_key: String,
    action: String,
}

async fn indexer_page(user: User, State(s): State<AppState>) -> Result<Response, AppError> {
    let url = crate::library::setting(&s.db, "indexer.url").await?.unwrap_or_default();
    let key = crate::library::setting(&s.db, "indexer.api_key").await?;
    let mut page = IndexerPage { user: Some(user), url, saved: key.is_some(), indexers: vec![], ok: None, error: None };
    list_indexers(&s.db, &mut page, key.as_deref()).await?;
    render(page)
}

/// Fills `page.indexers` from Prowlarr; a failure only shows as an error on the page.
async fn list_indexers(db: &sqlx::PgPool, page: &mut IndexerPage, key: Option<&str>) -> anyhow::Result<()> {
    if let Some(key) = key {
        match crate::library::prowlarr_indexers(db, &page.url, key).await {
            Ok(list) => page.indexers = list.map(|(_, l)| l).unwrap_or_default(),
            Err(e) if page.error.is_none() => page.error = Some(format!("{e:#}")),
            Err(_) => {}
        }
    }
    Ok(())
}

/// "test" checks the feed's capabilities and stores nothing; "save" stores the values as given, untested,
/// plus the ticked Prowlarr indexers (`ids`, repeated) when the form listed them (`listed`).
async fn indexer_save(user: User, State(s): State<AppState>, Form(form): Form<Vec<(String, String)>>) -> Result<Response, AppError> {
    let field = |k: &str| form.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str()).unwrap_or_default();
    let f = IndexerForm { url: field("url").to_owned(), api_key: field("api_key").to_owned(), action: field("action").to_owned() };
    let ids: Vec<&str> = form.iter().filter(|(n, v)| n == "ids" && v.parse::<i64>().is_ok()).map(|(_, v)| v.as_str()).collect();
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
        if !field("listed").is_empty() {
            save(&s.db, &[("indexer.ids", &ids.join(","))]).await?;
        }
        (Some("Saved.".into()), None)
    };
    let saved = stored.is_some() || (f.action == "save" && !api_key.is_empty());
    let mut page = IndexerPage { user: Some(user), url: f.url.trim().trim_end_matches('/').to_owned(), saved, indexers: vec![], ok, error };
    list_indexers(&s.db, &mut page, Some(api_key)).await?;
    if f.action == "test" && !field("listed").is_empty() {
        // keep the ticks as submitted, not as stored
        for x in &mut page.indexers {
            x.2 = ids.contains(&x.0.to_string().as_str());
        }
    }
    render(page)
}
