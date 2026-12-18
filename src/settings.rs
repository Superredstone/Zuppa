//! General settings page.
use askama::Template;
use axum::{
    Form, Router,
    extract::State,
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use serde::Deserialize;

use crate::{
    AppError, AppState,
    auth::User,
    library::{library_path, set_setting, setting},
    metadata::SOURCE_KEY,
    render,
};

pub fn routes() -> Router<AppState> {
    Router::new().route("/settings", get(page).post(save))
}

#[derive(Template)]
#[template(path = "settings.html")]
struct SettingsPage {
    user: Option<User>,
    source: String,
    path: String,
    acoustid_key: bool,
    saved: bool,
}

#[derive(Deserialize)]
struct Saved {
    #[serde(default)]
    saved: bool,
}

async fn page(user: User, State(s): State<AppState>, axum::extract::Query(q): axum::extract::Query<Saved>) -> Result<Response, AppError> {
    let source = setting(&s.db, SOURCE_KEY).await?.unwrap_or_else(|| "lidarr".into());
    render(SettingsPage {
        user: Some(user),
        source,
        path: library_path(&s.db).await?,
        acoustid_key: setting(&s.db, "acoustid.key").await?.is_some_and(|k| !k.is_empty()),
        saved: q.saved,
    })
}

#[derive(Deserialize)]
struct SettingsForm {
    source: String,
    path: String,
    #[serde(default)]
    acoustid_key: String,
}

async fn save(_: User, State(s): State<AppState>, Form(f): Form<SettingsForm>) -> Result<Response, AppError> {
    // Only known values reach the settings table.
    let source = if f.source == "musicbrainz" { "musicbrainz" } else { "lidarr" };
    set_setting(&s.db, SOURCE_KEY, source).await?;
    let path = f.path.trim();
    if !path.is_empty() {
        set_setting(&s.db, "library.path", path).await?;
    }
    // Blank keeps the saved key; a wrong key shows up as an error on the next scan.
    let key = f.acoustid_key.trim();
    if !key.is_empty() {
        set_setting(&s.db, "acoustid.key", key).await?;
    }
    Ok(Redirect::to("/settings?saved=true").into_response())
}
