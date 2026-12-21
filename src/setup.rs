//! Setup wizard steps after the admin account (step 1 lives in auth.rs).
use askama::Template;
use axum::{
    Form, Router,
    extract::{Path, Query, State},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;

use crate::{AppError, AppState, auth::User, render, sources::{ClientRow, KINDS, torznab::{self, IndexerRow}}};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/setup/clients", get(clients_page).post(clients_save))
        .route("/setup/clients/{id}/delete", post(clients_delete))
        .route("/setup/indexers", get(indexers_page).post(indexers_save))
        .route("/setup/indexers/{id}/delete", post(indexers_delete))
        .route("/setup/indexers/api-key", post(api_key_regenerate))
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

#[derive(Template)]
#[template(path = "setup_indexers.html")]
struct IndexersPage {
    user: Option<User>,
    indexers: Vec<IndexerRow>,
    /// The form's values; id 0 adds a new indexer.
    form: IndexerRow,
    /// Prowlarr indexers behind the form's feed as (id, name, ticked); empty for other feeds.
    sources: Vec<(i64, String, bool)>,
    /// Zuppa's own API key, for Prowlarr to push indexers with.
    api_key: String,
    ok: Option<String>,
    error: Option<String>,
}

fn blank_indexer() -> IndexerRow {
    IndexerRow { id: 0, name: String::new(), url: String::new(), api_key: String::new(), enabled: true, ids: None, prowlarr: None }
}

async fn indexers_page(user: User, State(s): State<AppState>, Query(q): Query<EditQuery>) -> Result<Response, AppError> {
    let indexers = IndexerRow::all(&s.db).await?;
    let form = q.edit.and_then(|id| indexers.iter().find(|i| i.id == id).cloned()).unwrap_or_else(blank_indexer);
    let mut page = IndexersPage { user: Some(user), indexers, form, sources: vec![], api_key: crate::api::key(&s.db).await?, ok: None, error: None };
    list_sources(&mut page).await;
    render(page)
}

/// Fills `page.sources` from Prowlarr for a saved or tested feed; a failure only shows as an error on the page.
async fn list_sources(page: &mut IndexersPage) {
    if page.form.api_key.is_empty() {
        return;
    }
    match page.form.sources().await {
        Ok(list) => page.sources = list.map(|(_, l)| l).unwrap_or_default(),
        Err(e) if page.error.is_none() => page.error = Some(format!("{e:#}")),
        Err(_) => {}
    }
}

/// "test" checks the feed's capabilities and stores nothing; "save" adds or updates the indexer as given, untested,
/// with the ticked Prowlarr indexers (`ids`, repeated) when the form listed them (`listed`).
async fn indexers_save(user: User, State(s): State<AppState>, Form(form): Form<Vec<(String, String)>>) -> Result<Response, AppError> {
    let field = |k: &str| form.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str()).unwrap_or_default();
    let id: i64 = field("id").parse().unwrap_or(0);
    let stored = IndexerRow::all(&s.db).await?.into_iter().find(|i| i.id == id);
    let ids: Vec<&str> = form.iter().filter(|(n, v)| n == "ids" && v.parse::<i64>().is_ok()).map(|(_, v)| v.as_str()).collect();
    let listed = !field("listed").is_empty();
    let form_row = IndexerRow {
        id,
        name: field("name").trim().to_owned(),
        url: field("url").trim().trim_end_matches('/').to_owned(),
        // A blank key keeps the saved one.
        api_key: match (field("api_key").trim(), &stored) {
            ("", Some(i)) => i.api_key.clone(),
            (k, _) => k.to_owned(),
        },
        enabled: !field("enabled").is_empty(),
        ids: if listed { Some(ids.join(",")) } else { stored.as_ref().and_then(|i| i.ids.clone()) },
        prowlarr: stored.and_then(|i| i.prowlarr),
    };
    let (mut ok, mut error) = (None, None);
    if form_row.name.is_empty() {
        error = Some("Give the indexer a name.".into());
    } else if field("action") == "test" {
        match torznab::test(&form_row.url, &form_row.api_key).await {
            Ok(()) => ok = Some(format!("{} answered.", form_row.name)),
            Err(e) => error = Some(format!("{e:#}")),
        }
    } else {
        let saved = sqlx::query(
            "INSERT INTO indexers (id, name, url, api_key, enabled, ids)
             VALUES (CASE WHEN $1 = 0 THEN nextval('indexers_id_seq') ELSE $1 END, $2, $3, $4, $5, $6)
             ON CONFLICT (id) DO UPDATE SET name = $2, url = $3, api_key = $4, enabled = $5, ids = $6",
        )
        .bind(form_row.id)
        .bind(&form_row.name)
        .bind(&form_row.url)
        .bind(&form_row.api_key)
        .bind(form_row.enabled)
        .bind(&form_row.ids)
        .execute(&s.db)
        .await;
        match saved {
            Ok(_) => return Ok(Redirect::to("/setup/indexers").into_response()),
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => error = Some("Another indexer has that name.".into()),
            Err(e) => return Err(e.into()),
        }
    }
    let indexers = IndexerRow::all(&s.db).await?;
    let mut page = IndexersPage { user: Some(user), indexers, form: form_row, sources: vec![], api_key: crate::api::key(&s.db).await?, ok, error };
    list_sources(&mut page).await;
    render(page)
}

async fn indexers_delete(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    sqlx::query("DELETE FROM indexers WHERE id = $1").bind(id).execute(&s.db).await?;
    Ok(Redirect::to("/setup/indexers").into_response())
}

async fn api_key_regenerate(_: User, State(s): State<AppState>) -> Result<Response, AppError> {
    crate::api::regenerate(&s.db).await?;
    Ok(Redirect::to("/setup/indexers").into_response())
}
