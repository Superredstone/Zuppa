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
    library::{set_setting, setting},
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
    saved: bool,
}

#[derive(Deserialize)]
struct Saved {
    #[serde(default)]
    saved: bool,
}

async fn page(user: User, State(s): State<AppState>, axum::extract::Query(q): axum::extract::Query<Saved>) -> Result<Response, AppError> {
    let source = setting(&s.db, SOURCE_KEY).await?.unwrap_or_else(|| "lidarr".into());
    render(SettingsPage { user: Some(user), source, saved: q.saved })
}

#[derive(Deserialize)]
struct SettingsForm {
    source: String,
}

async fn save(_: User, State(s): State<AppState>, Form(f): Form<SettingsForm>) -> Result<Response, AppError> {
    // Only known values reach the settings table.
    let source = if f.source == "musicbrainz" { "musicbrainz" } else { "lidarr" };
    set_setting(&s.db, SOURCE_KEY, source).await?;
    Ok(Redirect::to("/settings?saved=true").into_response())
}
