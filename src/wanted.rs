//! Wanted page: monitored albums still missing, and albums below the profile's upgrade target,
//! each with a plain-words reason and one-click actions.
use askama::Template;
use axum::{
    Router,
    extract::{Path, Query, State},
    http::HeaderMap,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use chrono::{DateTime, NaiveDate, Utc};
use sqlx::PgPool;
use std::collections::HashMap;

use crate::{
    AppError, AppState,
    auth::User,
    downloads::{AUTO_SEARCH, PROGRESS, search_album_now, search_wanted},
    library::{set_setting, setting},
    render,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/wanted", get(page))
        .route("/wanted/count", get(count))
        .route("/wanted/progress", get(progress))
        .route("/wanted/search", post(search_all))
        .route("/wanted/auto", post(auto_on))
        .route("/wanted/{id}/find", post(find))
        .route("/wanted/{id}/unmonitor", post(unmonitor))
        .route("/wanted/{id}/monitor", post(monitor))
        .route("/wanted/{id}/check", post(check))
}

/// One album row, ready to show.
pub struct Item {
    id: i64,
    mbid: String,
    title: String,
    year: String,
    artist_id: i64,
    artist: String,
    artist_mbid: String,
    /// Tab it is shown on: missing, upgrades or incomplete.
    tab: &'static str,
    /// Filter chip it belongs to: ready, nothing, downloading, upcoming (missing tab), upgrade or incomplete.
    cat: &'static str,
    label: &'static str,
    color: &'static str,
    detail: String,
    /// "MP3 320 → FLAC · 3 of 12 files below target" on the upgrades tab, "9 of 12 tracks · missing 3, 7, 11" on incomplete.
    note: Option<String>,
    /// Incomplete tab: only the tag totals were compared, the tracklist is not stored yet.
    unchecked: bool,
    /// Outcome of the click that re-rendered this row.
    flash: Option<String>,
}

impl Item {
    fn text(&self) -> String {
        format!("{} {}", self.artist, self.title).to_lowercase()
    }
}

struct Group {
    artist_id: i64,
    artist: String,
    mbid: String,
    items: Vec<Item>,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: i64,
    mbid: String,
    title: String,
    first_release_date: String,
    artist_id: i64,
    artist: String,
    artist_mbid: String,
    has_files: bool,
    last_search_at: Option<DateTime<Utc>>,
    last_search_note: Option<String>,
    dl_id: Option<i64>,
    dl_state: Option<String>,
    dl_title: Option<String>,
    dl_message: Option<String>,
    dl_at: Option<DateTime<Utc>>,
}

/// Monitored albums (or just `id`, monitored or not) with their latest download.
async fn rows(db: &PgPool, id: Option<i64>) -> Result<Vec<Row>, sqlx::Error> {
    sqlx::query_as(
        "SELECT r.id, r.mbid::text AS mbid, r.title, r.first_release_date, a.id AS artist_id, a.name AS artist,
                a.mbid::text AS artist_mbid, EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id) AS has_files,
                r.last_search_at, r.last_search_note,
                d.id AS dl_id, d.state AS dl_state, d.title AS dl_title, d.message AS dl_message, d.added_at AS dl_at
         FROM release_groups r JOIN artists a ON a.id = r.artist_id
         LEFT JOIN LATERAL (SELECT * FROM downloads d WHERE d.release_group_id = r.id ORDER BY d.id DESC LIMIT 1) d ON true
         WHERE ($1::bigint IS NULL AND r.monitored) OR r.id = $1
         ORDER BY a.sort_name, r.first_release_date, r.title",
    )
    .bind(id)
    .fetch_all(db)
    .await
}

/// (chip, tag label, tag color, explanation) for an album, newest event first.
fn status(r: &Row, today: NaiveDate, now: DateTime<Utc>, progress: Option<f64>) -> (&'static str, &'static str, &'static str, String) {
    let dl_title = r.dl_title.as_deref().unwrap_or_default();
    let dl_message = r.dl_message.as_deref().unwrap_or_default();
    match r.dl_state.as_deref() {
        Some("downloading") => {
            let pct = progress.map(|p| format!(", {:.0}% done", p * 100.0)).unwrap_or_default();
            return ("downloading", "Downloading", "is-link", format!("“{dl_title}”{pct}"));
        }
        Some("review") => {
            return ("downloading", "Needs your check", "is-warning", format!("Downloaded “{dl_title}” but didn't import it: {dl_message}"));
        }
        Some("upgrade") => return ("downloading", "Upgrade ready", "is-success", "Confirm the replacement on the Downloads page".into()),
        Some("imported") if !r.has_files => {
            return ("downloading", "Importing", "is-link", "Imported, waiting for the library scan to pick it up".into());
        }
        _ => {}
    }
    if !r.has_files {
        match release_date(&r.first_release_date) {
            None if r.first_release_date.is_empty() => {
                return ("upcoming", "No release date", "is-light", "MusicBrainz doesn't list a release date yet, so it isn't searched".into());
            }
            Some(d) if d > today => {
                return ("upcoming", "Upcoming", "is-info is-light", format!("Out {}; searched once it's released", until(today, d)));
            }
            _ => {}
        }
    }
    let sent = r.last_search_note.as_deref().is_some_and(|n| n.starts_with("Sent"));
    // The note is saved just after the download row it sent, so "Sent" means that download is the latest event.
    let failed_last = r.dl_state.as_deref() == Some("failed") && (sent || r.dl_at > r.last_search_at);
    match (&r.last_search_note, r.last_search_at) {
        _ if failed_last => ("ready", "Download failed", "is-danger", format!("“{dl_title}” failed ({dl_message}); the next search picks a different release")),
        (Some(note), Some(at)) if !sent => ("nothing", "Nothing usable", "is-warning", format!("Searched {}: {note}", ago(now, at))),
        // Sent, but its download was removed since.
        (Some(note), Some(at)) => ("ready", "Download removed", "is-light", format!("Searched {}: {note}", ago(now, at))),
        _ => ("ready", "Not searched yet", "is-light", "Find it now, or let automatic search get it".into()),
    }
}

/// A MusicBrainz date ("2024", "2024-05" or "2024-05-17") as its first possible day.
fn release_date(s: &str) -> Option<NaiveDate> {
    let full = match s.len() {
        4 => format!("{s}-01-01"),
        7 => format!("{s}-01"),
        _ => s.to_string(),
    };
    NaiveDate::parse_from_str(&full, "%Y-%m-%d").ok()
}

fn until(today: NaiveDate, d: NaiveDate) -> String {
    match (d - today).num_days() {
        1 => "tomorrow".into(),
        n if n < 60 => format!("in {n} days"),
        _ => format!("on {}", d.format("%-d %B %Y")),
    }
}

fn ago(now: DateTime<Utc>, at: DateTime<Utc>) -> String {
    let m = (now - at).num_minutes().max(0);
    match m {
        0 => "just now".into(),
        1..60 => format!("{m} min ago"),
        60..1440 => format!("{}h ago", m / 60),
        1440..2880 => "yesterday".into(),
        _ => format!("{} days ago", m / 1440),
    }
}

/// Albums with files (unsure matches aside, see `downloads::album_rank`) below the "upgrade until" format of their
/// artist's profile: id → description.
async fn below_target(db: &PgPool, ids: &[i64]) -> anyhow::Result<HashMap<i64, String>> {
    let profiles = crate::settings::qualities(db).await?;
    // (album, profile, extension, bitrate, bit depth)
    type FileRow = (i64, i64, String, Option<i32>, Option<i32>);
    let files: Vec<FileRow> = sqlx::query_as(
        "SELECT r.id, a.quality_profile_id, f.format, f.bitrate, f.bit_depth FROM files f JOIN release_groups r ON r.id = f.release_group_id
         JOIN artists a ON a.id = r.artist_id WHERE r.id = ANY($1) AND a.quality_profile_id IS NOT NULL AND f.match_confidence >= $2",
    )
    .bind(ids)
    .bind(crate::library::review_below(db).await?)
    .fetch_all(db)
    .await?;
    let mut by_album: HashMap<(i64, i64), Vec<_>> = HashMap::new();
    for (id, profile, ext, br, bd) in files {
        by_album.entry((id, profile)).or_default().push((ext, br, bd));
    }
    let mut out = HashMap::new();
    for ((id, profile), files) in by_album {
        let Some(q) = profiles.get(&profile) else { continue };
        let Some(target) = q.formats.iter().find(|f| Some(f.id) == q.upgrade_until) else { continue };
        let cutoff = q.rank(target);
        // A file not rescanned since bitrates were added has no format yet: skip, as search_wanted does.
        let Some(formats) = files.iter().map(|(ext, br, bd)| q.file_format(ext, *br, *bd)).collect::<Option<Vec<_>>>() else { continue };
        let Some(worst) = formats.iter().max_by_key(|f| q.rank(f)) else { continue };
        if q.rank(worst) > cutoff {
            let below = formats.iter().filter(|f| q.rank(f) > cutoff).count();
            out.insert(id, format!("{} → {} · {below} of {} files below target", worst.name, target.name, formats.len()));
        }
    }
    Ok(out)
}

/// "missing 3, 7, 11" (disc-track when there are several discs), at most 8 numbers.
fn missing_text(missing: &[(i32, i32)]) -> String {
    let multi = missing.iter().any(|m| m.0 != missing[0].0);
    let mut nums: Vec<String> = missing.iter().take(8).map(|(d, t)| if multi { format!("{d}-{t}") } else { t.to_string() }).collect();
    if missing.len() > 8 {
        nums.push("…".into());
    }
    format!("missing {}", nums.join(", "))
}

/// Incomplete albums among `ids`: (note, unchecked). Stored tracklists are compared like the album page;
/// albums without one by their tag totals.
pub(crate) async fn incomplete(db: &PgPool, ids: &[i64]) -> anyhow::Result<HashMap<i64, (String, bool)>> {
    use crate::library::{TagCheck, TrackFile, merge_tracks};
    use crate::metadata::musicbrainz::Track;
    let mut out = HashMap::new();
    for (id, _, c) in crate::library::unchecked_albums(db).await? {
        if let TagCheck::Short(have, want) = c
            && ids.contains(&id)
        {
            out.insert(id, (format!("Tags say {have} of {want} tracks"), true));
        }
    }
    // (album, disc, position, title, recording, length ms, medium format)
    type TrackRow = (i64, i32, i32, String, String, Option<i32>, Option<String>);
    let tracks: Vec<TrackRow> = sqlx::query_as(
        "SELECT t.release_group_id, t.disc, t.position, t.title, t.recording_id, t.length_ms, t.format FROM tracks t
         JOIN release_groups r ON r.id = t.release_group_id WHERE t.release_group_id = ANY($1)
           AND (r.tracks_fetched OR EXISTS (SELECT 1 FROM tracks o WHERE o.release_group_id = r.id AND NOT o.custom))
         ORDER BY t.disc, t.position",
    )
    .bind(ids)
    .fetch_all(db)
    .await?;
    let mut by_album: HashMap<i64, (Vec<Track>, Vec<TrackFile>)> = HashMap::new();
    for (rg, disc, position, title, recording_id, length_ms, format) in tracks {
        by_album.entry(rg).or_default().0.push(Track { disc, position, title, recording_id, length_ms, format });
    }
    let files: Vec<TrackFile> =
        sqlx::query_as("SELECT id, release_group_id, disc, track, title, format, path, mb_recording_id, duration FROM files WHERE release_group_id = ANY($1)")
            .bind(by_album.keys().copied().collect::<Vec<_>>())
            .fetch_all(db)
            .await?;
    for f in files {
        if let Some(a) = f.release_group_id.and_then(|rg| by_album.get_mut(&rg)) {
            a.1.push(f);
        }
    }
    for (id, (tracks, files)) in by_album {
        let rows = merge_tracks(tracks, files);
        let missing: Vec<(i32, i32)> = rows.iter().filter(|r| r.file.is_none()).map(|r| (r.disc.unwrap_or(1), r.track.unwrap_or(0))).collect();
        if !missing.is_empty() {
            let total = rows.iter().filter(|r| r.track.is_some() && r.disc.is_some()).count();
            out.insert(id, (format!("{} of {total} tracks · {}", total - missing.len(), missing_text(&missing)), false));
        }
    }
    Ok(out)
}

/// Rows for the missing tab (no files), the upgrades tab or the incomplete tab, optionally just album `id`.
async fn items(db: &PgPool, id: Option<i64>, tab: &'static str) -> anyhow::Result<Vec<Item>> {
    let rows = rows(db, id).await?;
    let ids: Vec<i64> = rows.iter().filter(|r| r.has_files).map(|r| r.id).collect();
    let notes: HashMap<i64, (String, bool)> = match tab {
        "upgrades" => below_target(db, &ids).await?.into_iter().map(|(k, v)| (k, (v, false))).collect(),
        "incomplete" => incomplete(db, &ids).await?,
        _ => HashMap::new(),
    };
    let downloading = rows.iter().any(|r| r.dl_state.as_deref() == Some("downloading"));
    let progress: HashMap<i64, f64> = if downloading {
        crate::downloads::all_items(db).await.map(|(t, _)| t).unwrap_or_default().into_iter().filter_map(|(_, t)| Some((t.download_id?, t.progress))).collect()
    } else {
        HashMap::new()
    };
    let (today, now) = (chrono::Local::now().date_naive(), Utc::now());
    Ok(rows
        .into_iter()
        .filter(|r| if tab == "missing" { !r.has_files } else { notes.contains_key(&r.id) })
        .map(|r| {
            let (mut cat, mut label, mut color, mut detail) = status(&r, today, now, r.dl_id.and_then(|d| progress.get(&d).copied()));
            let (note, unchecked) = notes.get(&r.id).cloned().unzip();
            let unchecked = unchecked.unwrap_or(false);
            match tab {
                "upgrades" => cat = "upgrade",
                // Search status is about whole-album searches, which skip albums that have files.
                "incomplete" if cat != "downloading" => {
                    (cat, label, color) = ("incomplete", "Incomplete", "is-warning is-light");
                    detail = if unchecked {
                        "Tracklist not checked yet; Check now compares it file by file".into()
                    } else {
                        "Choose a release to fill the gaps; Zuppa asks before replacing anything".into()
                    };
                }
                _ => {}
            }
            Item {
                tab,
                cat,
                note,
                unchecked,
                id: r.id,
                year: r.first_release_date.chars().take(4).collect(),
                title: r.title,
                artist_id: r.artist_id,
                artist: r.artist,
                artist_mbid: r.artist_mbid,
                mbid: r.mbid,
                label,
                color,
                detail,
                flash: None,
            }
        })
        .collect())
}

pub(crate) const TABS: [&str; 3] = ["missing", "upgrades", "incomplete"];

/// A tab's albums for MCP. Missing leaves out albums not released yet: `calendar` has those.
pub(crate) async fn overview(db: &PgPool, tab: &'static str) -> anyhow::Result<serde_json::Value> {
    Ok(items(db, None, tab)
        .await?
        .iter()
        .filter(|i| i.cat != "upcoming")
        .map(|i| {
            let mut row = serde_json::json!({ "album_id": i.id, "artist": i.artist, "title": i.title, "year": i.year, "status": i.label, "detail": i.detail });
            if let Some(note) = &i.note {
                row["note"] = note.as_str().into();
            }
            if i.unchecked {
                row["tracklist_unchecked"] = true.into();
            }
            row
        })
        .collect())
}

#[derive(Template)]
#[template(path = "wanted.html")]
struct WantedPage {
    user: Option<User>,
    tab: &'static str,
    groups: Vec<Group>,
    /// (chip, label, count)
    chips: Vec<(&'static str, &'static str, usize)>,
    total: usize,
    auto: bool,
    has_target: bool,
    /// Incomplete tab: albums whose tracklist is still being fetched in the background, and whether that runs.
    unchecked: usize,
    filling: bool,
}

#[derive(serde::Deserialize, Default)]
struct Tab {
    #[serde(default)]
    tab: String,
}

impl Tab {
    fn name(&self) -> &'static str {
        match self.tab.as_str() {
            "upgrades" => "upgrades",
            "incomplete" => "incomplete",
            _ => "missing",
        }
    }
}

async fn page(user: User, State(s): State<AppState>, Query(t): Query<Tab>) -> Result<Response, AppError> {
    let tab = t.name();
    let items = items(&s.db, None, tab).await?;
    let chips = if tab != "missing" {
        vec![]
    } else {
        [("ready", "Ready to search"), ("nothing", "Nothing usable"), ("downloading", "Downloading"), ("upcoming", "Upcoming")]
            .into_iter()
            .map(|(c, l)| (c, l, items.iter().filter(|i| i.cat == c).count()))
            .collect()
    };
    let total = items.len();
    let mut groups: Vec<Group> = vec![];
    for i in items {
        match groups.last_mut() {
            Some(g) if g.artist_id == i.artist_id => g.items.push(i),
            _ => groups.push(Group { artist_id: i.artist_id, artist: i.artist.clone(), mbid: i.artist_mbid.clone(), items: vec![i] }),
        }
    }
    let has_target =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM artists a JOIN quality_profiles p ON p.id = a.quality_profile_id WHERE p.upgrade_until IS NOT NULL)")
            .fetch_one(&s.db)
            .await?;
    let unchecked = if tab == "incomplete" {
        crate::library::unchecked_albums(&s.db).await?.into_iter().filter(|a| a.2 == crate::library::TagCheck::Unknown).count()
    } else {
        0
    };
    render(WantedPage {
        user: Some(user),
        tab,
        unchecked,
        filling: crate::library::filling_tracklists(),
        groups,
        chips,
        total,
        auto: setting(&s.db, AUTO_SEARCH).await?.as_deref() == Some("on"),
        has_target,
    })
}

#[derive(Template)]
#[template(path = "wanted_row.html")]
struct RowFragment {
    i: Item,
}

#[derive(Template)]
#[template(
    source = r#"<div class="box p-3 mb-2 wanted-row" data-cat="gone" data-text=""><span class="icon has-text-success"><i class="fas fa-check"></i></span> {{ msg }}</div>"#,
    ext = "html"
)]
struct Gone {
    msg: String,
}

/// Re-renders album `id`'s row with a message; a row that no longer belongs on the page just shows the message.
async fn row(db: &PgPool, id: i64, flash: Option<String>, tab: &'static str) -> Result<Response, AppError> {
    match items(db, Some(id), tab).await?.into_iter().next() {
        Some(mut i) => {
            i.flash = flash;
            render(RowFragment { i })
        }
        None => render(Gone { msg: flash.unwrap_or_else(|| "Done".into()) }),
    }
}

async fn find(_: User, State(s): State<AppState>, Path(id): Path<i64>, Query(t): Query<Tab>) -> Result<Response, AppError> {
    let note = search_album_now(&s.db, id).await.unwrap_or_else(|e| format!("Search failed: {e:#}"));
    row(&s.db, id, Some(note), t.name()).await
}

/// Albums with a file below the profile's upgrade target.
pub(crate) async fn upgrade_ids(db: &PgPool, monitored: bool) -> anyhow::Result<Vec<i64>> {
    let ids: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM release_groups r WHERE monitored = $1 AND EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id)")
            .bind(monitored)
            .fetch_all(db)
            .await?;
    Ok(below_target(db, &ids).await?.into_keys().collect())
}

/// Incomplete tab: fetches and stores the album's tracklist now, then shows what it says.
async fn check(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let mbid: String = sqlx::query_scalar("SELECT mbid::text FROM release_groups WHERE id = $1").bind(id).fetch_one(&s.db).await?;
    let checked = crate::library::cached_tracklist(&s.db, id, &mbid).await;
    let current: bool = sqlx::query_scalar("SELECT tracks_fetched FROM release_groups WHERE id = $1").bind(id).fetch_one(&s.db).await?;
    let flash = Some(match checked {
        Ok(_) if current => "Tracklist checked".into(),
        Ok(_) => "Couldn't get a new tracklist, so the stored one is used".into(),
        Err(e) => format!("Couldn't get the tracklist: {e:#}"),
    });
    match items(&s.db, Some(id), "incomplete").await?.into_iter().next() {
        Some(mut i) => {
            i.flash = flash;
            render(RowFragment { i })
        }
        None => render(Gone { msg: "Every track is there".into() }),
    }
}

#[derive(Template)]
#[template(
    source = r#"<div class="box p-3 mb-2 wanted-row" data-cat="gone" data-text="">
  <span class="has-text-grey">“{{ title }}” won't be searched any more.</span>
  <button class="button is-small is-ghost" hx-post="/wanted/{{ id }}/monitor?tab={{ tab }}" hx-target="closest .wanted-row" hx-swap="outerHTML">Undo</button>
</div>"#,
    ext = "html"
)]
struct Unmonitored {
    id: i64,
    title: String,
    tab: &'static str,
}

async fn unmonitor(_: User, State(s): State<AppState>, Path(id): Path<i64>, Query(t): Query<Tab>) -> Result<Response, AppError> {
    let title: String = sqlx::query_scalar("UPDATE release_groups SET monitored = false WHERE id = $1 RETURNING title").bind(id).fetch_one(&s.db).await?;
    render(Unmonitored { id, title, tab: t.name() })
}

async fn monitor(_: User, State(s): State<AppState>, Path(id): Path<i64>, Query(t): Query<Tab>) -> Result<Response, AppError> {
    sqlx::query("UPDATE release_groups SET monitored = true WHERE id = $1").bind(id).execute(&s.db).await?;
    row(&s.db, id, None, t.name()).await
}

/// Albums that could be searched for now.
pub(crate) async fn missing(db: &PgPool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT count(*) FROM release_groups r WHERE monitored
           AND first_release_date <> '' AND first_release_date <= to_char(now(), 'YYYY-MM-DD')
           AND NOT EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id)
           AND NOT EXISTS (SELECT 1 FROM downloads d WHERE d.release_group_id = r.id AND d.state <> 'failed')",
    )
    .fetch_one(db)
    .await
}

/// Nav badge.
async fn count(_: User, State(s): State<AppState>) -> Result<Response, AppError> {
    Ok(badge(&s.db).await?.into_response())
}

/// The sidebar badge's HTML, empty when nothing is missing.
pub(crate) async fn badge(db: &PgPool) -> Result<String, sqlx::Error> {
    let n = missing(db).await?;
    Ok(if n > 0 { format!(r#"<span class="tag is-rounded is-warning ml-1">{n}</span>"#) } else { String::new() })
}

#[derive(Template)]
#[template(path = "wanted_progress.html")]
struct Progress {
    /// (searched, to search); None when no search is running.
    p: Option<(usize, usize)>,
}

#[derive(serde::Deserialize)]
struct Watching {
    #[serde(default)]
    watching: bool,
}

/// Search-all progress; once a search the page was watching ends, the page reloads to show the new statuses.
async fn progress(_: User, Query(w): Query<Watching>) -> Result<Response, AppError> {
    let p = *PROGRESS.lock().unwrap();
    if p.is_none() && w.watching {
        let mut h = HeaderMap::new();
        h.insert("HX-Refresh", "true".parse().unwrap());
        return Ok((h, "").into_response());
    }
    render(Progress { p })
}

async fn search_all(_: User, State(s): State<AppState>) -> Result<Response, AppError> {
    let db = s.db.clone();
    tokio::spawn(async move {
        if let Err(e) = search_wanted(&db, true, None, None).await {
            tracing::warn!("searching wanted albums: {e:#}");
        }
    });
    render(Progress { p: Some((0, 0)) })
}

async fn auto_on(_: User, State(s): State<AppState>) -> Result<Response, AppError> {
    set_setting(&s.db, AUTO_SEARCH, "on").await?;
    let db = s.db.clone();
    tokio::spawn(async move {
        if let Err(e) = search_wanted(&db, false, None, None).await {
            tracing::warn!("searching wanted albums: {e:#}");
        }
    });
    Ok(Redirect::to("/wanted").into_response())
}

#[cfg(test)]
mod tests {
    #[test]
    fn missing_list() {
        assert_eq!(missing_text(&[(1, 3), (1, 7)]), "missing 3, 7");
        assert_eq!(missing_text(&[(1, 3), (2, 1)]), "missing 1-3, 2-1");
        assert_eq!(missing_text(&(1..=9).map(|t| (1, t)).collect::<Vec<_>>()), "missing 1, 2, 3, 4, 5, 6, 7, 8, …");
    }

    use super::*;

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn missing_skips_unreleased_and_running(db: PgPool) {
        sqlx::raw_sql(
            "INSERT INTO artists (id, mbid, name, sort_name) VALUES (1, gen_random_uuid(), 'A', 'A');
             INSERT INTO release_groups (id, artist_id, mbid, title, monitored, first_release_date) VALUES
               (1, 1, gen_random_uuid(), 'Missing', true, '2000'), (2, 1, gen_random_uuid(), 'Unreleased', true, '9000-01-01'),
               (3, 1, gen_random_uuid(), 'Downloading', true, '2000'), (4, 1, gen_random_uuid(), 'Unmonitored', false, '2000');
             INSERT INTO downloads (release_group_id, title) VALUES (3, 'x');",
        )
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(missing(&db).await.unwrap(), 1);
    }

    fn row(date: &str) -> Row {
        Row {
            id: 1,
            mbid: String::new(),
            title: "A".into(),
            first_release_date: date.into(),
            artist_id: 1,
            artist: "B".into(),
            artist_mbid: String::new(),
            has_files: false,
            last_search_at: None,
            last_search_note: None,
            dl_id: None,
            dl_state: None,
            dl_title: None,
            dl_message: None,
            dl_at: None,
        }
    }

    #[test]
    fn statuses() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 20).unwrap();
        let now = Utc::now();
        assert_eq!(status(&row("2020"), today, now, None).0, "ready");
        assert_eq!(status(&row(""), today, now, None).0, "upcoming");
        let up = status(&row("2026-12-30"), today, now, None);
        assert_eq!((up.0, up.3.as_str()), ("upcoming", "Out in 10 days; searched once it's released"));
        let mut r = row("2020");
        r.last_search_at = Some(now - chrono::Duration::hours(3));
        r.last_search_note = Some("No results found".into());
        assert_eq!(status(&r, today, now, None), ("nothing", "Nothing usable", "is-warning", "Searched 3h ago: No results found".into()));
        // A download that failed after the last search wins.
        r.dl_state = Some("failed".into());
        r.dl_at = Some(now);
        assert_eq!(status(&r, today, now, None).1, "Download failed");
        // Sent and then failed: the download row is a moment older than the note.
        r.last_search_note = Some("Sent “X”".into());
        r.last_search_at = Some(now);
        r.dl_at = Some(now - chrono::Duration::seconds(2));
        assert_eq!(status(&r, today, now, None).1, "Download failed");
        r.dl_state = Some("downloading".into());
        r.dl_title = Some("X".into());
        assert_eq!(status(&r, today, now, Some(0.43)).3, "“X”, 43% done");
    }

    #[test]
    fn dates() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 20).unwrap();
        assert_eq!(release_date("2027"), NaiveDate::from_ymd_opt(2027, 1, 1));
        assert_eq!(release_date("2027-03"), NaiveDate::from_ymd_opt(2027, 3, 1));
        assert_eq!(until(today, NaiveDate::from_ymd_opt(2026, 12, 21).unwrap()), "tomorrow");
        assert_eq!(until(today, NaiveDate::from_ymd_opt(2027, 6, 1).unwrap()), "on 1 June 2027");
        let now = Utc::now();
        assert_eq!(ago(now, now), "just now");
        assert_eq!(ago(now, now - chrono::Duration::days(3)), "3 days ago");
    }

    /// The same file is good enough for one artist's profile and below the target of another's.
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn upgrades_follow_the_artists_profile(db: PgPool) {
        sqlx::raw_sql(
            "INSERT INTO quality_profiles (id, name, format_ids, upgrade_until)
                 SELECT p, p::text, ARRAY(SELECT id FROM formats WHERE name = 'FLAC' OR p = 91 ORDER BY name = 'FLAC' DESC, id),
                        CASE WHEN p <> 92 THEN (SELECT id FROM formats WHERE name = CASE WHEN p = 90 THEN 'FLAC' ELSE 'MP3 320' END) END
                 FROM unnest(ARRAY[90, 91, 92]) p;
             INSERT INTO artists (id, mbid, name, sort_name, quality_profile_id) SELECT p, gen_random_uuid(), 'A', 'A', p FROM unnest(ARRAY[90, 91, 92]) p;
             INSERT INTO release_groups (id, mbid, artist_id, title) SELECT id, gen_random_uuid(), id, 'B' FROM artists;
             INSERT INTO files (path, size, format, bitrate, release_group_id, match_confidence) SELECT id::text, 1, 'mp3', 320, id, 1.0 FROM artists;",
        )
        .execute(&db)
        .await
        .unwrap();
        let below = below_target(&db, &[90, 91, 92]).await.unwrap();
        assert_eq!(below.keys().copied().collect::<Vec<_>>(), [90]);
        let cutoffs: Vec<_> = {
            let mut all = Vec::new();
            for album in [90, 92] {
                let q = crate::settings::album_quality(&db, album).await.unwrap();
                all.push((q.allowed.len(), q.cutoff()));
            }
            all
        };
        assert_eq!(cutoffs, [(1, Some(0)), (1, None)]);
    }
}
