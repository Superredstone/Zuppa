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
    downloads::{CHECK_SECS, MIN_SCORE, SEARCH_HOURS},
    library::{REVIEW_BELOW, library_path, review_below, set_setting, setting, setting_num},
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
    auto_search: bool,
    search_hours: u64,
    min_score: i32,
    check_secs: u64,
    review_below: f32,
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
        auto_search: setting(&s.db, crate::downloads::AUTO_SEARCH).await?.as_deref() == Some("on"),
        search_hours: setting_num(&s.db, SEARCH_HOURS, 6).await?,
        min_score: setting_num(&s.db, MIN_SCORE, 100).await?,
        check_secs: setting_num(&s.db, CHECK_SECS, 30).await?,
        review_below: review_below(&s.db).await?,
        saved: q.saved,
    })
}

#[derive(Deserialize)]
struct SettingsForm {
    source: String,
    path: String,
    #[serde(default)]
    acoustid_key: String,
    /// Checkbox: present only when ticked.
    auto_search: Option<String>,
    search_hours: u64,
    min_score: i32,
    check_secs: u64,
    review_below: f32,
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
    set_setting(&s.db, crate::downloads::AUTO_SEARCH, if f.auto_search.is_some() { "on" } else { "off" }).await?;
    // Clamped so a typo can't hammer indexers or clients.
    set_setting(&s.db, SEARCH_HOURS, &f.search_hours.max(1).to_string()).await?;
    let min = if [0, 100, 150, 200, 300].contains(&f.min_score) { f.min_score } else { 100 };
    set_setting(&s.db, MIN_SCORE, &min.to_string()).await?;
    set_setting(&s.db, CHECK_SECS, &f.check_secs.max(5).to_string()).await?;
    set_setting(&s.db, REVIEW_BELOW, &f.review_below.clamp(0.0, 1.0).to_string()).await?;
    if f.auto_search.is_some() {
        let db = s.db.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::downloads::search_wanted(&db, false, None, None).await {
                tracing::warn!("searching wanted albums: {e:#}");
            }
        });
    }
    Ok(Redirect::to("/settings?saved=true").into_response())
}
