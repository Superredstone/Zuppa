//! General settings page.
use askama::Template;
use axum::{
    Form, Router,
    extract::Path,
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;

use crate::sources::torznab::{Format, Quality, Release};

use crate::{
    AppError, AppState,
    auth::{User, base_url},
    downloads::{CHECK_SECS, SEARCH_HOURS},
    library::{OVERRIDE_IMAGES, REVIEW_BELOW, review_below, set_setting, setting, setting_num},
    metadata::SOURCE_KEY,
    render,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/settings", get(page).post(save))
        .route("/settings/refetch", post(refetch))
        .route("/settings/refetch/progress", get(refetch_progress))
        .route("/settings/lidarr", get(lidarr_page))
        .route("/settings/lidarr/key", post(lidarr_key_new))
        .route("/settings/quality", get(quality_page))
        .route("/settings/quality/new", post(quality_new))
        .route("/settings/quality/{id}/{action}", post(quality_edit))
        .route("/settings/formats", get(formats_page))
        .route("/settings/formats/new", post(format_new))
        .route("/settings/formats/test", get(format_test))
        .route("/settings/formats/{id}/{action}", post(format_edit))
}

#[derive(Template)]
#[template(path = "settings.html")]
struct SettingsPage {
    user: Option<User>,
    source: String,
    acoustid_key: bool,
    auto_search: bool,
    override_images: bool,
    update_check: bool,
    suggestions: bool,
    search_hours: u64,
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
    let source = setting(&s.db, SOURCE_KEY).await?.unwrap_or_else(|| "skyhook".into());
    render(SettingsPage {
        user: Some(user),
        source,
        acoustid_key: setting(&s.db, "acoustid.key").await?.is_some_and(|k| !k.is_empty()),
        auto_search: setting(&s.db, crate::downloads::AUTO_SEARCH).await?.as_deref() == Some("on"),
        override_images: setting(&s.db, OVERRIDE_IMAGES).await?.as_deref() == Some("on"),
        search_hours: setting_num(&s.db, SEARCH_HOURS, 6).await?,
        update_check: setting(&s.db, crate::version::CHECK).await?.as_deref() != Some("off"),
        suggestions: crate::suggestions::enabled(&s.db).await?,
        check_secs: setting_num(&s.db, CHECK_SECS, 30).await?,
        review_below: review_below(&s.db).await?,
        saved: q.saved,
    })
}

#[derive(Deserialize)]
struct SettingsForm {
    source: String,
    #[serde(default)]
    acoustid_key: String,
    /// Checkbox: present only when ticked.
    auto_search: Option<String>,
    override_images: Option<String>,
    suggestions: Option<String>,
    update_check: Option<String>,
    search_hours: u64,
    check_secs: u64,
    review_below: f32,
}

async fn save(_: User, State(s): State<AppState>, Form(f): Form<SettingsForm>) -> Result<Response, AppError> {
    // Only known values reach the settings table.
    let source = if f.source == "musicbrainz" { "musicbrainz" } else { "skyhook" };
    set_setting(&s.db, SOURCE_KEY, source).await?;
    // Blank keeps the saved key; a wrong key shows up as an error on the next scan.
    let key = f.acoustid_key.trim();
    if !key.is_empty() {
        set_setting(&s.db, "acoustid.key", key).await?;
    }
    let was_on = crate::library::setting(&s.db, crate::downloads::AUTO_SEARCH).await?.as_deref() == Some("on");
    set_setting(&s.db, crate::downloads::AUTO_SEARCH, if f.auto_search.is_some() { "on" } else { "off" }).await?;
    set_setting(&s.db, crate::version::CHECK, if f.update_check.is_some() { "on" } else { "off" }).await?;
    crate::version::set_enabled(f.update_check.is_some());
    // Clamped so a typo can't hammer indexers or clients.
    set_setting(&s.db, SEARCH_HOURS, &f.search_hours.max(1).to_string()).await?;
    set_setting(&s.db, CHECK_SECS, &f.check_secs.max(5).to_string()).await?;
    set_setting(&s.db, REVIEW_BELOW, &f.review_below.clamp(0.0, 1.0).to_string()).await?;
    set_setting(&s.db, crate::suggestions::ENABLED, if f.suggestions.is_some() { "on" } else { "off" }).await?;
    let overriding = setting(&s.db, OVERRIDE_IMAGES).await?.as_deref() == Some("on");
    set_setting(&s.db, OVERRIDE_IMAGES, if f.override_images.is_some() { "on" } else { "off" }).await?;
    if f.override_images.is_some() && !overriding {
        crate::library::write_images(s.db.clone());
    }
    // Only on switching it on: other saves wait for the interval.
    if f.auto_search.is_some() && !was_on {
        let db = s.db.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::downloads::search_wanted(&db, false, None, None).await {
                tracing::warn!("searching wanted albums: {e:#}");
            }
        });
    }
    Ok(Redirect::to("/settings?saved=true").into_response())
}

#[derive(Template)]
#[template(path = "settings_refetch.html")]
struct RefetchProgress {
    /// (stage, done, total); None when no refetch is running.
    p: Option<(&'static str, usize, usize)>,
}

async fn refetch(_: User, State(s): State<AppState>) -> Result<Response, AppError> {
    crate::library::start_refetch(&s.db).await?;
    render(RefetchProgress { p: crate::library::refetch_progress() })
}

async fn refetch_progress(_: User) -> Result<Response, AppError> {
    render(RefetchProgress { p: crate::library::refetch_progress() })
}

const PROFILE: &str = "search.profile";

pub(crate) async fn all_formats(db: &sqlx::PgPool) -> Result<Vec<Format>, sqlx::Error> {
    sqlx::query_as("SELECT id, name, keywords, min_mb, max_mb, fallback FROM formats ORDER BY position, id").fetch_all(db).await
}

/// (id, name, allowed format ids, upgrade target)
type Profile = (i64, String, Vec<i64>, Option<i64>);

/// The profile new artists get; the first one if none is set.
pub(crate) async fn default_profile(db: &sqlx::PgPool) -> Result<Option<Profile>, sqlx::Error> {
    sqlx::query_as("SELECT id, name, format_ids, upgrade_until FROM quality_profiles WHERE id = default_quality_profile()").fetch_optional(db).await
}

/// Every format plus the default profile's allowed ones.
pub(crate) async fn default_quality(db: &sqlx::PgPool) -> Result<Quality, sqlx::Error> {
    let (allowed, upgrade_until) = default_profile(db).await?.map(|(_, _, allowed, until)| (allowed, until)).unwrap_or_default();
    Ok(Quality { formats: all_formats(db).await?, allowed, upgrade_until })
}

/// The profile of the album's artist.
pub(crate) async fn album_quality(db: &sqlx::PgPool, album: i64) -> Result<Quality, sqlx::Error> {
    let (allowed, upgrade_until) = sqlx::query_as(
        "SELECT p.format_ids, p.upgrade_until FROM release_groups r JOIN artists a ON a.id = r.artist_id JOIN quality_profiles p ON p.id = a.quality_profile_id
         WHERE r.id = $1",
    )
    .bind(album)
    .fetch_optional(db)
    .await?
    .unwrap_or_default();
    Ok(Quality { formats: all_formats(db).await?, allowed, upgrade_until })
}

pub(crate) async fn quality_profiles(db: &sqlx::PgPool) -> Result<Vec<Profile>, sqlx::Error> {
    sqlx::query_as("SELECT id, name, format_ids, upgrade_until FROM quality_profiles ORDER BY id").fetch_all(db).await
}

/// Every profile by id, for work on many albums.
pub(crate) async fn qualities(db: &sqlx::PgPool) -> Result<std::collections::HashMap<i64, Quality>, sqlx::Error> {
    let formats = all_formats(db).await?;
    Ok(quality_profiles(db)
        .await?
        .into_iter()
        .map(|(id, _, allowed, upgrade_until)| (id, Quality { formats: formats.clone(), allowed, upgrade_until }))
        .collect())
}

struct ProfileView {
    id: i64,
    name: String,
    /// What new artists get.
    is_default: bool,
    /// Artists using it.
    artists: i64,
    /// Root folders giving it to new artists.
    root_folders: i64,
    /// (format id, name, allowed): allowed ones in profile order, then the rest greyed out.
    rows: Vec<(i64, String, bool)>,
    allowed: usize,
    /// Format id upgrades stop at; None = upgrades off.
    upgrade_until: Option<i64>,
}

#[derive(Template)]
#[template(path = "settings_quality.html")]
struct QualityPage {
    user: Option<User>,
    profiles: Vec<ProfileView>,
}

#[derive(Template)]
#[template(path = "settings_quality_list.html")]
struct QualityList {
    profiles: Vec<ProfileView>,
}

async fn profiles(db: &sqlx::PgPool) -> Result<Vec<ProfileView>, sqlx::Error> {
    let formats = all_formats(db).await?;
    // `Profile`, then whether it is the default, and how many artists and root folders use it.
    type Row = (i64, String, Vec<i64>, Option<i64>, bool, i64, i64);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, name, format_ids, upgrade_until, id = default_quality_profile(), (SELECT count(*) FROM artists WHERE quality_profile_id = p.id),
                (SELECT count(*) FROM root_folders WHERE quality_profile_id = p.id)
         FROM quality_profiles p ORDER BY id",
    )
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, name, ids, upgrade_until, is_default, artists, root_folders)| {
            let mut rows: Vec<_> = ids.iter().filter_map(|i| formats.iter().find(|f| f.id == *i)).map(|f| (f.id, f.name.clone(), true)).collect();
            let allowed = rows.len();
            rows.extend(formats.iter().filter(|f| !ids.contains(&f.id)).map(|f| (f.id, f.name.clone(), false)));
            // An upgrade target the profile no longer allows means nothing; show it as off.
            let upgrade_until = upgrade_until.filter(|u| ids.contains(u));
            ProfileView { id, name, is_default, artists, root_folders, rows, allowed, upgrade_until }
        })
        .collect())
}

async fn quality_page(user: User, State(s): State<AppState>) -> Result<Response, AppError> {
    render(QualityPage { user: Some(user), profiles: profiles(&s.db).await? })
}

/// Inserts `{base}`, `{base} 2`, ... until the name is free; returns the new id.
async fn insert_unique(db: &sqlx::PgPool, base: &str, sql: &'static str, ids: &[i64]) -> Result<i64, sqlx::Error> {
    for n in 1.. {
        let name = if n == 1 { base.to_string() } else { format!("{base} {n}") };
        if let Some(id) = sqlx::query_scalar(sql).bind(&name).bind(ids).fetch_optional(db).await? {
            return Ok(id);
        }
    }
    unreachable!()
}

/// New profile: a copy of the default one, so the user edits a working setup.
async fn quality_new(_: User, State(s): State<AppState>) -> Result<Response, AppError> {
    let allowed = default_quality(&s.db).await?.allowed;
    let sql = "INSERT INTO quality_profiles (name, format_ids) VALUES ($1, $2) ON CONFLICT (name) DO NOTHING RETURNING id";
    insert_unique(&s.db, "New profile", sql, &allowed).await?;
    render(QualityList { profiles: profiles(&s.db).await? })
}

#[derive(Deserialize)]
struct EditForm {
    #[serde(default)]
    format: i64,
    #[serde(default)]
    name: String,
    /// Format id for "Upgrade until", blank = off.
    #[serde(default)]
    until: String,
}

/// Every click saves at once and returns the refreshed list (htmx swaps it in).
async fn quality_edit(_: User, State(s): State<AppState>, Path((id, action)): Path<(i64, String)>, Form(f): Form<EditForm>) -> Result<Response, AppError> {
    let mut ids: Vec<i64> =
        sqlx::query_scalar("SELECT format_ids FROM quality_profiles WHERE id = $1").bind(id).fetch_optional(&s.db).await?.unwrap_or_default();
    let pos = ids.iter().position(|x| *x == f.format);
    match (action.as_str(), pos) {
        ("rename", _) => {
            let sql = "UPDATE quality_profiles SET name = $2 WHERE id = $1 AND NOT EXISTS (SELECT 1 FROM quality_profiles WHERE name = $2)";
            rename(&s.db, sql, id, &f.name).await?
        }
        ("use", _) => set_setting(&s.db, PROFILE, &id.to_string()).await?,
        ("upgrade_until", _) => {
            let until = f.until.parse::<i64>().ok().filter(|u| ids.contains(u));
            sqlx::query("UPDATE quality_profiles SET upgrade_until = $2 WHERE id = $1").bind(id).bind(until).execute(&s.db).await?;
        }
        // One in use or for new artists stays, so every artist has one.
        ("delete", _) => {
            sqlx::query(
                "DELETE FROM quality_profiles p WHERE id = $1 AND id <> default_quality_profile()
                   AND NOT EXISTS (SELECT 1 FROM artists WHERE quality_profile_id = p.id)
                   AND NOT EXISTS (SELECT 1 FROM root_folders WHERE quality_profile_id = p.id)",
            )
            .bind(id)
            .execute(&s.db)
            .await?;
        }
        // Keep at least one allowed format, or the profile would never grab anything.
        ("toggle", Some(i)) if ids.len() > 1 => {
            ids.remove(i);
        }
        ("toggle", None) if all_formats(&s.db).await?.iter().any(|x| x.id == f.format) => ids.push(f.format),
        ("up", Some(i)) if i > 0 => ids.swap(i, i - 1),
        ("down", Some(i)) if i + 1 < ids.len() => ids.swap(i, i + 1),
        _ => {}
    }
    if matches!(action.as_str(), "toggle" | "up" | "down") {
        sqlx::query("UPDATE quality_profiles SET format_ids = $2 WHERE id = $1").bind(id).bind(&ids).execute(&s.db).await?;
    }
    render(QualityList { profiles: profiles(&s.db).await? })
}

/// Renames a profile or format; blank or taken names keep the old one (the list shows the real name).
async fn rename(db: &sqlx::PgPool, sql: &'static str, id: i64, name: &str) -> Result<(), sqlx::Error> {
    let name = name.trim();
    if !name.is_empty() {
        sqlx::query(sql).bind(id).bind(name).execute(db).await?;
    }
    Ok(())
}

#[derive(Template)]
#[template(path = "settings_formats.html")]
struct FormatsPage {
    user: Option<User>,
    formats: Vec<Format>,
}

#[derive(Template)]
#[template(path = "settings_formats_list.html")]
struct FormatsList {
    formats: Vec<Format>,
}

/// Size presets offered next to each format: (label, min MB, max MB per file).
const PRESETS: [(&str, &str, &str); 5] = [
    ("Any size", "", ""),
    ("Lossy (1–25 MB)", "1", "25"),
    ("MP3 320 (4–30 MB)", "4", "30"),
    ("FLAC (10–150 MB)", "10", "150"),
    ("Hi-res (30–300 MB)", "30", "300"),
];

async fn formats_page(user: User, State(s): State<AppState>) -> Result<Response, AppError> {
    render(FormatsPage { user: Some(user), formats: all_formats(&s.db).await? })
}

async fn format_new(_: User, State(s): State<AppState>) -> Result<Response, AppError> {
    // Placed just before the fallback so its keywords are checked; it starts without keywords, so it matches nothing yet.
    let sql = "INSERT INTO formats (name, position) VALUES ($1, (SELECT coalesce(max(position), 0) FROM formats WHERE NOT fallback) + 1 + 0 * cardinality($2::bigint[]))
               ON CONFLICT (name) DO NOTHING RETURNING id";
    insert_unique(&s.db, "New format", sql, &[]).await?;
    sqlx::query("UPDATE formats SET position = (SELECT max(position) + 1 FROM formats) WHERE fallback").execute(&s.db).await?;
    render(FormatsList { formats: all_formats(&s.db).await? })
}

#[derive(Deserialize)]
struct FormatForm {
    #[serde(default)]
    name: String,
    #[serde(default)]
    keyword: String,
    #[serde(default)]
    min_mb: String,
    #[serde(default)]
    max_mb: String,
    /// "min|max" from the preset dropdown; overrides min_mb/max_mb.
    #[serde(default)]
    preset: String,
}

/// Blank means no limit; otherwise a whole, non-negative number of MB.
fn mb(v: &str) -> Option<i32> {
    v.trim().parse::<f64>().ok().filter(|n| *n >= 0.0).map(|n| n.round() as i32)
}

async fn format_edit(_: User, State(s): State<AppState>, Path((id, action)): Path<(i64, String)>, Form(f): Form<FormatForm>) -> Result<Response, AppError> {
    let db = &s.db;
    match action.as_str() {
        "rename" => {
            let sql = "UPDATE formats SET name = $2 WHERE id = $1 AND NOT EXISTS (SELECT 1 FROM formats WHERE name = $2)";
            rename(db, sql, id, &f.name).await?
        }
        "keyword_add" => {
            // Several at once, comma separated; stored lowercase, matched as whole words.
            for k in f.keyword.split(',').map(|k| k.trim().to_lowercase()).filter(|k| !k.is_empty()) {
                sqlx::query("UPDATE formats SET keywords = array_append(keywords, $2) WHERE id = $1 AND NOT fallback AND NOT $2 = ANY(keywords)")
                    .bind(id)
                    .bind(&k)
                    .execute(db)
                    .await?;
            }
        }
        "keyword_remove" => {
            sqlx::query("UPDATE formats SET keywords = array_remove(keywords, $2) WHERE id = $1").bind(id).bind(&f.keyword).execute(db).await?;
        }
        "size" => {
            let (min, max) = match f.preset.split_once('|') {
                Some((a, b)) => (mb(a), mb(b)),
                None => (mb(&f.min_mb), mb(&f.max_mb)),
            };
            // Swapped limits are what the user meant, not an empty range.
            let (min, max) = match (min, max) {
                (Some(a), Some(b)) if a > b => (Some(b), Some(a)),
                v => v,
            };
            sqlx::query("UPDATE formats SET min_mb = $2, max_mb = $3 WHERE id = $1").bind(id).bind(min).bind(max).execute(db).await?;
        }
        "up" | "down" => {
            // Swap match order with the neighbour; the fallback stays last. Positions are unique: new formats take max + 1.
            let sql = if action == "up" {
                "WITH me AS (SELECT id, position FROM formats WHERE id = $1 AND NOT fallback),
                 other AS (SELECT f.id, f.position FROM formats f, me WHERE NOT f.fallback AND f.position < me.position ORDER BY f.position DESC LIMIT 1)
                 UPDATE formats SET position = CASE WHEN formats.id = me.id THEN other.position ELSE me.position END
                 FROM me, other WHERE formats.id IN (me.id, other.id)"
            } else {
                "WITH me AS (SELECT id, position FROM formats WHERE id = $1 AND NOT fallback),
                 other AS (SELECT f.id, f.position FROM formats f, me WHERE NOT f.fallback AND f.position > me.position ORDER BY f.position LIMIT 1)
                 UPDATE formats SET position = CASE WHEN formats.id = me.id THEN other.position ELSE me.position END
                 FROM me, other WHERE formats.id IN (me.id, other.id)"
            };
            sqlx::query(sql).bind(id).execute(db).await?;
        }
        "delete" => {
            let mut tx = db.begin().await?;
            if sqlx::query("DELETE FROM formats WHERE id = $1 AND NOT fallback").bind(id).execute(&mut *tx).await?.rows_affected() == 1 {
                sqlx::query("UPDATE quality_profiles SET format_ids = array_remove(format_ids, $1)").bind(id).execute(&mut *tx).await?;
            }
            tx.commit().await?;
        }
        _ => {}
    }
    render(FormatsList { formats: all_formats(db).await? })
}

#[derive(Deserialize)]
struct TestQuery {
    #[serde(default)]
    title: String,
    #[serde(default)]
    size_mb: String,
    #[serde(default)]
    files: String,
}

/// htmx fragment for the "Test a release title" box.
async fn format_test(_: User, State(s): State<AppState>, axum::extract::Query(q): axum::extract::Query<TestQuery>) -> Result<Response, AppError> {
    if q.title.trim().is_empty() {
        return Ok(axum::response::Html("").into_response());
    }
    let quality = default_quality(&s.db).await?;
    let r = Release {
        title: q.title.clone(),
        link: String::new(),
        size: q.size_mb.trim().parse::<f64>().map(|m| (m * 1_000_000.0) as i64).unwrap_or(0),
        files: q.files.trim().parse().ok(),
        seeders: None,
        indexer: None,
    };
    let (class, text) = match quality.detect(&q.title) {
        None => ("is-warning", "No format matches and there is no fallback format.".to_string()),
        Some(f) => match (quality.allowed.iter().position(|id| *id == f.id), Quality::size_check(f, &r)) {
            (None, _) => ("is-warning", format!("Matches {}, but the default profile doesn't allow it.", f.name)),
            (_, Err(e)) => ("is-danger", format!("Matches {}. Rejected: {e}.", f.name)),
            (Some(i), Ok(())) => ("is-success", format!("Matches {}: choice #{} in the default profile.", f.name, i + 1)),
        },
    };
    let html = format!(
        r#"<div class="notification {class} py-2" role="status">{}</div>"#,
        askama::filters::escape(&text, askama::filters::Html).map(|e| e.to_string()).unwrap_or_default()
    );
    Ok(axum::response::Html(html).into_response())
}

// ---- Lidarr API ----

#[derive(Template)]
#[template(path = "settings_lidarr.html")]
struct LidarrPage {
    user: Option<User>,
    url: String,
    api_key: String,
}

async fn lidarr_page(user: User, State(s): State<AppState>, headers: HeaderMap) -> Result<Response, AppError> {
    render(LidarrPage { user: Some(user), url: base_url(&headers), api_key: crate::api::key(&s.db).await? })
}

async fn lidarr_key_new(_: User, State(s): State<AppState>) -> Result<Response, AppError> {
    crate::api::regenerate(&s.db).await?;
    Ok(Redirect::to("/settings/lidarr").into_response())
}

#[cfg(test)]
mod quality_tests {
    use super::*;

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn a_quality_profile_of_a_root_folder_stays(db: sqlx::PgPool) {
        let state = || State(AppState { db: db.clone() });
        let user = || User { username: "u".into() };
        assert!(quality_new(user(), state()).await.is_ok());
        let id = profiles(&db).await.unwrap().last().unwrap().id;
        let delete = async || {
            let form = Form(EditForm { format: 0, name: String::new(), until: String::new() });
            assert!(quality_edit(user(), state(), Path((id, "delete".into())), form).await.is_ok());
            QualityList { profiles: profiles(&db).await.unwrap() }
        };
        sqlx::query("INSERT INTO root_folders (name, path, quality_profile_id) VALUES ('Two', '/two', $1)").bind(id).execute(&db).await.unwrap();
        let list = delete().await;
        assert_eq!(list.profiles.iter().find(|p| p.id == id).map(|p| p.root_folders), Some(1));
        let html = list.render().unwrap();
        assert!(html.contains("and 1 root folder.") && !html.contains(&format!("/{id}/delete")));
        sqlx::query("UPDATE root_folders SET quality_profile_id = NULL").execute(&db).await.unwrap();
        assert!(delete().await.profiles.iter().all(|p| p.id != id));
    }
}

#[cfg(test)]
mod lidarr_tests {
    use super::*;

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn lidarr_key_needs_a_login(db: sqlx::PgPool) {
        let session = uuid::Uuid::new_v4();
        sqlx::query("WITH u AS (INSERT INTO users (username, password_hash) VALUES ('a', 'x') RETURNING id) INSERT INTO sessions (token, user_id, expires_at) SELECT $1, id, now() + interval '1 day' FROM u")
            .bind(session).execute(&db).await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/settings/lidarr", listener.local_addr().unwrap());
        let app = routes().with_state(AppState { db: db.clone() });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
        let cookie = format!("zuppa_session={session}");

        let old = crate::api::key(&db).await.unwrap();
        let refused = http.get(&url).send().await.unwrap();
        assert!(refused.status().is_redirection() && !refused.text().await.unwrap().contains(&old));
        assert!(http.post(format!("{url}/key")).send().await.unwrap().status().is_redirection());
        assert_eq!(crate::api::key(&db).await.unwrap(), old, "a new key needs a login too");

        let page = http.get(&url).header("cookie", &cookie).send().await.unwrap().text().await.unwrap();
        assert!(page.contains(&old) && page.contains(url.trim_end_matches("/settings/lidarr")));
        assert!(http.post(format!("{url}/key")).header("cookie", &cookie).send().await.unwrap().status().is_redirection());
        assert_ne!(crate::api::key(&db).await.unwrap(), old);
    }
}
