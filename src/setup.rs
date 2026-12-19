//! Setup wizard steps after the admin account (step 1 lives in auth.rs).
use askama::Template;
use axum::{
    Form, Router,
    extract::{Path, Query, State},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;

use crate::{AppError, AppState, auth::User, render, sources::{ClientRow, KINDS, torznab}};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/setup/clients", get(clients_page).post(clients_save))
        .route("/setup/clients/{id}/delete", post(clients_delete))
        .route("/setup/indexer", get(indexer_page).post(indexer_save))
}

#[derive(Template)]
#[template(path = "setup_clients.html")]
struct ClientsPage {
    user: Option<User>,
    clients: Vec<ClientRow>,
    /// The form's values; id 0 adds a new client.
    form: ClientRow,
    ok: Option<String>,
    error: Option<String>,
}

impl ClientsPage {
    fn kinds(&self) -> &'static [(&'static str, &'static str)] {
        KINDS
    }
}

#[derive(Deserialize)]
struct EditQuery {
    edit: Option<i64>,
}

#[derive(Deserialize)]
struct ClientForm {
    #[serde(default)]
    id: i64,
    kind: String,
    name: String,
    url: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    /// Checkbox: present only when ticked.
    enabled: Option<String>,
    action: String,
}

fn blank() -> ClientRow {
    ClientRow {
        id: 0,
        kind: "qbittorrent".into(),
        name: String::new(),
        url: "http://qbittorrent:8080".into(),
        username: "admin".into(),
        password: String::new(),
        enabled: true,
    }
}

async fn clients_page(user: User, State(s): State<AppState>, Query(q): Query<EditQuery>) -> Result<Response, AppError> {
    let clients = ClientRow::all(&s.db).await?;
    let form = q.edit.and_then(|id| clients.iter().find(|c| c.id == id).cloned()).unwrap_or_else(blank);
    render(ClientsPage { user: Some(user), clients, form, ok: None, error: None })
}

/// "test" checks the login and stores nothing; "save" adds or updates the client as given, untested.
async fn clients_save(user: User, State(s): State<AppState>, Form(f): Form<ClientForm>) -> Result<Response, AppError> {
    let stored = ClientRow::all(&s.db).await?.into_iter().find(|c| c.id == f.id);
    let form = ClientRow {
        id: f.id,
        kind: f.kind,
        name: f.name.trim().to_owned(),
        url: f.url.trim().trim_end_matches('/').to_owned(),
        username: f.username,
        // A blank password keeps the saved one.
        password: match (f.password.as_str(), &stored) {
            ("", Some(c)) => c.password.clone(),
            _ => f.password,
        },
        enabled: f.enabled.is_some(),
    };
    let (mut ok, mut error) = (None, None);
    if !KINDS.iter().any(|(k, _)| *k == form.kind) {
        error = Some("Pick a client type.".into());
    } else if form.name.is_empty() {
        error = Some("Give the client a name.".into());
    } else if f.action == "test" {
        match async { form.connect().await?.version().await }.await {
            Ok(v) => ok = Some(format!("Connected to {} {v}.", form.name)),
            Err(e) => error = Some(format!("{e:#}")),
        }
    } else {
        // shortcut: password stored in plain text, it must be sent to the client as is; encrypt at rest if the DB is shared.
        let saved = sqlx::query(
            "INSERT INTO download_clients (id, kind, name, url, username, password, enabled)
             VALUES (CASE WHEN $1 = 0 THEN nextval('download_clients_id_seq') ELSE $1 END, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (id) DO UPDATE SET kind = $2, name = $3, url = $4, username = $5, password = $6, enabled = $7",
        )
        .bind(form.id)
        .bind(&form.kind)
        .bind(&form.name)
        .bind(&form.url)
        .bind(&form.username)
        .bind(&form.password)
        .bind(form.enabled)
        .execute(&s.db)
        .await;
        match saved {
            Ok(_) => return Ok(Redirect::to("/setup/clients").into_response()),
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => error = Some("Another client has that name.".into()),
            Err(e) => return Err(e.into()),
        }
    }
    let clients = ClientRow::all(&s.db).await?;
    render(ClientsPage { user: Some(user), clients, form, ok, error })
}

/// Removes a client; its unfinished downloads are marked failed so auto search can try those albums again.
async fn clients_delete(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let mut tx = s.db.begin().await?;
    sqlx::query("UPDATE downloads SET state = 'failed', message = 'Its download client was removed' WHERE client_id = $1 AND state = 'downloading'")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM download_clients WHERE id = $1").bind(id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Redirect::to("/setup/clients").into_response())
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
