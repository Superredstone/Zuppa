//! Downloads: live status of what Zuppa sent to the download clients, and auto-import of finished ones.
use anyhow::Context;
use askama::Template;
use axum::{
    Router,
    extract::{Path, State},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use sqlx::PgPool;
use std::{collections::HashMap, path::PathBuf, time::Duration};

use crate::{
    AppError, AppState,
    auth::User,
    custom::{Refused, refuse},
    library::{self, PathFields},
    render,
    sources::{ClientRow, qbittorrent::Torrent, torznab::words, ytdlp},
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/downloads", get(page))
        .route("/downloads/list", get(list))
        .route("/downloads/active", get(active))
        .route("/downloads/{id}/import", get(import_preview).post(import_anyway))
        .route("/downloads/{id}/remove", post(remove))
        .route("/downloads/{id}/retry", post(retry))
        .route("/downloads/{id}/replace", post(replace))
        .route("/downloads/{id}/discard", post(discard))
        .route("/search", post(search_now))
}

#[derive(serde::Deserialize)]
struct SearchScope {
    artist: Option<i64>,
    album: Option<i64>,
}

/// Manual search: all wanted albums, one artist's, or one album (monitored or not), whatever `search.auto` says.
async fn search_now(_: User, State(s): State<AppState>, axum::extract::Query(q): axum::extract::Query<SearchScope>) -> Response {
    tokio::spawn(async move {
        if let Err(e) = search_wanted(&s.db, true, q.artist, q.album).await {
            tracing::warn!("searching wanted albums: {e:#}");
        }
    });
    Redirect::to("/downloads").into_response()
}

#[derive(Template)]
#[template(path = "downloads.html")]
struct DownloadsPage {
    user: Option<User>,
    upgrades: Vec<Upgrade>,
    /// Why Replace, Remove or Retry was refused; empty otherwise.
    error: String,
    /// The review queue may help with `error`.
    review_link: bool,
    q: String,
    sort: String,
}

/// Downloads filter, from the page URL and the polled list's query.
#[derive(serde::Deserialize, Default)]
struct ListQuery {
    #[serde(default)]
    q: String,
    /// Column to sort by, `-` first for descending; empty keeps the clients' order.
    #[serde(default)]
    sort: String,
}

/// A finished upgrade waiting for Replace or Discard.
#[derive(sqlx::FromRow)]
struct Upgrade {
    id: i64,
    album: String,
    title: String,
    /// Files the upgrade brings, where they will go.
    targets: Vec<String>,
    /// The album's files now, deleted on Replace.
    old: Vec<String>,
    album_id: i64,
    /// Files only guessed to be the album's; they wait in the review queue and Replace keeps them.
    unsure: i64,
}

async fn page(user: User, State(s): State<AppState>, axum::extract::Query(lq): axum::extract::Query<ListQuery>) -> Result<Response, AppError> {
    show(user, &s.db, lq, String::new(), false).await
}

async fn show(user: User, db: &PgPool, lq: ListQuery, error: String, review_link: bool) -> Result<Response, AppError> {
    let upgrades = sqlx::query_as(
        "SELECT d.id, r.title AS album, d.title, d.targets,
                ARRAY(SELECT f.path FROM files f WHERE f.release_group_id = r.id AND f.match_confidence >= $1 ORDER BY f.path) AS old,
                r.id AS album_id, (SELECT count(*) FROM files f WHERE f.release_group_id = r.id AND f.match_confidence < $1) AS unsure
         FROM downloads d JOIN release_groups r ON r.id = d.release_group_id WHERE d.state = 'upgrade' ORDER BY d.id",
    )
    .bind(library::review_below(db).await?)
    .fetch_all(db)
    .await?;
    render(DownloadsPage { user: Some(user), upgrades, error, review_link, q: lq.q, sort: lq.sort })
}

/// Held while an import, Replace or Discard works on files, so two can't work on the same ones.
pub(crate) static IMPORTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn replace(user: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let db = s.db.clone();
    // Spawned so that leaving the page can't stop it halfway.
    match tokio::spawn(async move { replace_files(&db, id).await }).await? {
        Ok(()) => Ok(Redirect::to("/downloads").into_response()),
        Err(e) => match e.downcast_ref::<InTheWay>() {
            Some(InTheWay(paths)) => {
                let why = in_the_way(&s.db, paths).await?;
                show(user, &s.db, ListQuery::default(), why, true).await
            }
            None => Err(e.into()),
        },
    }
}

/// Files at the places an upgrade needs that Replace may not touch.
#[derive(Debug)]
struct InTheWay(Vec<String>);

impl std::fmt::Display for InTheWay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "in the way and not confirmed files of this album: {}", self.0.join(", "))
    }
}

impl std::error::Error for InTheWay {}

/// Tells the user what to do about the files in the way: those in the review queue can be decided there.
async fn in_the_way(db: &PgPool, paths: &[String]) -> anyhow::Result<String> {
    let queued: Vec<String> = sqlx::query_scalar(
        "SELECT path FROM files WHERE path = ANY($1) AND CASE WHEN release_group_id IS NULL THEN NOT ignored ELSE match_confidence < $2 END",
    )
    .bind(paths)
    .bind(library::review_below(db).await?)
    .fetch_all(db)
    .await?;
    let (unsure, other): (Vec<&str>, Vec<&str>) = paths.iter().map(String::as_str).partition(|p| queued.iter().any(|q| q == p));
    let mut why = "Nothing was replaced, and the upgrade is still waiting.".to_owned();
    if !unsure.is_empty() {
        why += &format!(" In the way, and Zuppa isn't sure which album this is: {}. Review it first, then click Replace again.", unsure.join(", "));
    }
    if !other.is_empty() {
        why += &format!(" In the way, and not a confirmed file of this album: {}. Move or rename it first, then click Replace again.", other.join(", "));
    }
    Ok(why)
}

/// Confirmed upgrade: puts the staged files in place of the album's current ones (not its unsure matches), which are only deleted
/// once the new ones are in place and saved. On an error everything goes back to where it was.
async fn replace_files(db: &PgPool, id: i64) -> anyhow::Result<()> {
    let _lock = IMPORTING.lock().await;
    let (rg, staged, targets): (i64, Vec<String>, Vec<String>) =
        sqlx::query_as("SELECT release_group_id, staged, targets FROM downloads WHERE id = $1 AND state = 'upgrade'").bind(id).fetch_one(db).await?;
    let old: Vec<String> = sqlx::query_scalar("SELECT path FROM files WHERE release_group_id = $1 AND match_confidence >= $2")
        .bind(rg)
        .bind(library::review_below(db).await?)
        .fetch_all(db)
        .await?;
    let stage_dir = staged_dir(db, id).await?;
    let roots = library::mounted_roots(db).await?;
    // Committed after the files have moved, so that only the commit itself can still fail then.
    let mut tx = db.begin().await?;
    sqlx::query("DELETE FROM files WHERE path = ANY($1)").bind(&old).execute(&mut *tx).await?;
    pin(&mut *tx, &targets, rg).await?;
    sqlx::query("UPDATE downloads SET state = 'imported', imported_at = now(), message = $2, staged = '{}' WHERE id = $1")
        .bind(id)
        .bind(format!("Upgrade replaced {} files with {}", old.len(), targets.len()))
        .execute(&mut *tx)
        .await?;
    let (aside, moved) = tokio::task::spawn_blocking(move || swap(id, &old, &staged, &targets, &roots)).await??;
    if let Err(e) = tx.commit().await {
        tokio::task::spawn_blocking(move || {
            undo(&moved);
            undo(&aside);
        })
        .await?;
        return Err(e.into());
    }
    tokio::task::spawn_blocking(move || {
        for (_, p) in aside {
            if let Err(e) = std::fs::remove_file(&p) {
                tracing::warn!("deleting the replaced file {}: {e}", p.display());
            }
        }
        // Best effort: what's left is an empty folder.
        let _ = std::fs::remove_dir_all(stage_dir);
    })
    .await?;
    crate::jobs::enqueue_once(db, "library_scan", serde_json::Value::Null).await?;
    crate::notify::library_changed(db);
    Ok(())
}

/// Files that were moved, as (from, to).
type Moves = Vec<(PathBuf, PathBuf)>;

/// Sets the `old` files aside and moves the staged ones to their targets. Returns both groups of moves;
/// on an error they are undone.
fn swap(id: i64, old: &[String], staged: &[String], targets: &[String], roots: &[String]) -> anyhow::Result<(Moves, Moves)> {
    for to in targets {
        library::root_there(roots, to.as_ref())?;
    }
    for from in staged {
        anyhow::ensure!(std::path::Path::new(from).exists(), "the staged file {from} is gone; discard this upgrade");
    }
    let (mut aside, mut moved) = (Moves::new(), Moves::new());
    let res = (|| {
        for (i, p) in old.iter().enumerate() {
            let p = PathBuf::from(p);
            // Beside the song, as Discard deletes the staging folder. Short, as the song's name may already have
            // the longest length, and without an extension, so scans skip it.
            // shortcut: a crash before the end leaves these to be renamed back by hand; restore them at startup if that ever happens.
            let to = p.with_file_name(format!(".zuppa-old-{id}-{i}"));
            anyhow::ensure!(!to.exists(), "{} is left from an earlier try; rename it back or delete it", to.display());
            match std::fs::rename(&p, &to) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("setting {} aside", p.display())),
                Ok(()) => aside.push((p, to)),
            }
        }
        let taken: Vec<String> = targets.iter().filter(|t| std::path::Path::new(t).exists()).cloned().collect();
        if !taken.is_empty() {
            return Err(InTheWay(taken).into());
        }
        for (from, to) in staged.iter().zip(targets) {
            let (from, to) = (PathBuf::from(from), PathBuf::from(to));
            anyhow::ensure!(!to.exists(), "{} exists and is not a confirmed file of this album", to.display());
            let dir = to.parent().context("no parent folder")?;
            library::create_folder(roots, dir)?;
            std::fs::rename(&from, &to).with_context(|| format!("moving {} to {}", from.display(), to.display()))?;
            moved.push((from, to));
        }
        Ok(())
    })();
    if let Err(e) = res {
        undo(&moved);
        undo(&aside);
        return Err(e);
    }
    Ok((aside, moved))
}

fn undo(moves: &Moves) {
    for (from, to) in moves.iter().rev() {
        if let Err(e) = std::fs::rename(to, from) {
            tracing::error!("moving {} back to {}: {e}", to.display(), from.display());
        }
    }
}

async fn discard(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    // Spawned so that leaving the page can't stop it halfway.
    tokio::spawn(async move { discard_files(&s.db, id).await }).await??;
    Ok(Redirect::to("/downloads").into_response())
}

/// Rejected upgrade: deletes the staged copy only and keeps the release as failed so it isn't grabbed again.
async fn discard_files(db: &PgPool, id: i64) -> anyhow::Result<()> {
    let _lock = IMPORTING.lock().await;
    delete_staged(db, id).await?;
    sqlx::query("UPDATE downloads SET state = 'failed', message = 'Upgrade discarded', staged = '{}' WHERE id = $1 AND state = 'upgrade'")
        .bind(id)
        .execute(db)
        .await?;
    // An upload has no release to avoid and no client that lists it, so its row would never go away.
    sqlx::query("DELETE FROM downloads WHERE id = $1 AND state = 'failed' AND client_id IS NULL AND link = '' AND hash = ''").bind(id).execute(db).await?;
    Ok(())
}

/// Deletes a download's staging folder, if it has one. The caller holds `IMPORTING`.
async fn delete_staged(db: &PgPool, id: i64) -> anyhow::Result<()> {
    let dir = staged_dir(db, id).await?;
    tokio::task::spawn_blocking(move || match std::fs::remove_dir_all(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).with_context(|| format!("deleting {}", dir.display())),
        _ => Ok(()),
    })
    .await?
}

/// Root folder of the download's artist.
async fn root_dir(db: &PgPool, id: i64) -> sqlx::Result<PathBuf> {
    let path: String = sqlx::query_scalar(
        "SELECT f.path FROM downloads d JOIN release_groups r ON r.id = d.release_group_id JOIN artists a ON a.id = r.artist_id
         JOIN root_folders f ON f.id = a.root_folder_id WHERE d.id = $1",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    Ok(path.into())
}

/// Where an upgrade is staged: in the artist's root folder, so that Replace only has to move files on one disk.
async fn staging_dir(db: &PgPool, id: i64) -> anyhow::Result<PathBuf> {
    Ok(root_dir(db, id).await?.join(library::UPGRADES_DIR).join(id.to_string()))
}

/// Where the upgrade waiting for a decision was staged; the artist may have got another root folder since.
async fn staged_dir(db: &PgPool, id: i64) -> anyhow::Result<PathBuf> {
    let file: Option<String> = sqlx::query_scalar("SELECT staged[1] FROM downloads WHERE id = $1").bind(id).fetch_optional(db).await?.flatten();
    let dir = file.as_deref().and_then(|f| std::path::Path::new(f).parent());
    // The folder gets deleted, so it must be one of ours.
    match dir.filter(|d| d.ends_with(std::path::Path::new(library::UPGRADES_DIR).join(id.to_string()))) {
        Some(d) => Ok(d.to_owned()),
        None => staging_dir(db, id).await,
    }
}

/// Pins files to the album the user picked, like a review-queue decision: they count as the
/// album's at once, and the next scan fills in tags and keeps the match even when those name another album.
async fn pin(db: impl sqlx::PgExecutor<'_>, paths: &[String], rg: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO files (path, size, format, manual_release_group_id, release_group_id, match_confidence)
         SELECT p, 0, '', $2, $2, 1.0 FROM UNNEST($1::text[]) p
         ON CONFLICT (path) DO UPDATE SET manual_release_group_id = $2, release_group_id = $2, match_confidence = 1.0, seen_at = now()",
    )
    .bind(paths)
    .bind(rg)
    .execute(db)
    .await?;
    Ok(())
}

/// SQL condition on `downloads d`: it waits for the user. A failed one only counts while it is its album's
/// newest download and the user hasn't already dealt with it.
pub(crate) const NEEDS_CHECK: &str = "(d.state = 'review' OR d.state = 'failed'
    AND d.message NOT IN ('Ignored', 'Retried with a new search', 'Upgrade discarded')
    AND NOT EXISTS (SELECT 1 FROM downloads n WHERE n.release_group_id = d.release_group_id AND n.id > d.id))";

#[derive(sqlx::FromRow)]
pub(crate) struct DownloadRow {
    pub(crate) id: i64,
    pub(crate) album_id: i64,
    pub(crate) album: String,
    pub(crate) artist_id: i64,
    pub(crate) artist: String,
    pub(crate) title: String,
    pub(crate) state: String,
    pub(crate) message: String,
    /// The torrent's info hash; empty for Soulseek and uploads.
    pub(crate) hash: String,
    /// Name of the client it was sent to.
    pub(crate) client: Option<String>,
    pub(crate) added_at: chrono::DateTime<chrono::Utc>,
    /// See `NEEDS_CHECK`.
    pub(crate) needs_check: bool,
}

impl DownloadRow {
    /// Whether to show this row, which no client holds, as left behind. A new grab may take a while to show up on its client.
    pub(crate) fn left_behind(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        self.needs_check || self.state == "downloading" && now - self.added_at > chrono::TimeDelta::minutes(5)
    }
}

#[derive(Template)]
#[template(path = "downloads_list.html")]
struct DownloadsList {
    /// Unfinished business that no client holds any more, newest first.
    gone: Vec<DownloadRow>,
    torrents: Vec<(Torrent, Option<DownloadRow>)>,
    /// Every item before filtering as (key, name, `news`), for screen readers.
    news: Vec<(String, String, &'static str)>,
    /// Quick filters as (query, label, count over all items).
    chips: Vec<(&'static str, &'static str, usize)>,
    /// How many items there are before filtering.
    total: usize,
    q: String,
    sort: String,
    /// Clients that could not be reached, or a hint when none is set up.
    errors: Vec<String>,
}

/// What the clients hold with its `downloads` row, the rows no client holds any more, and problems to show.
pub(crate) async fn tracked(db: &PgPool) -> anyhow::Result<(Vec<(Torrent, Option<DownloadRow>)>, Vec<DownloadRow>, Vec<String>)> {
    let (torrents, mut errors) = all_items(db).await?;
    if errors.is_empty() && ClientRow::enabled(db).await?.is_empty() {
        errors.push("No download client is set up; add one under Download clients.".into());
    }
    let rows: Vec<DownloadRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT d.id, r.id AS album_id, r.title AS album, a.id AS artist_id, a.name AS artist, d.title, d.state, d.message, d.hash, c.name AS client, d.added_at,
                {NEEDS_CHECK} AS needs_check
         FROM downloads d JOIN release_groups r ON r.id = d.release_group_id JOIN artists a ON a.id = r.artist_id
         LEFT JOIN download_clients c ON c.id = d.client_id"
    )))
    .fetch_all(db)
    .await?;
    let mut rows: HashMap<i64, DownloadRow> = rows.into_iter().map(|r| (r.id, r)).collect();
    let all = torrents
        .into_iter()
        .map(|(_, t)| {
            let row = t.download_id.and_then(|id| rows.remove(&id));
            (t, row)
        })
        .collect();
    Ok((all, rows.into_values().collect(), errors))
}

#[derive(Template)]
#[template(path = "downloads_active.html")]
struct ActiveDownloads {
    items: Vec<(Torrent, DownloadRow)>,
    /// How many more there are than `items`.
    more: usize,
    /// A client could not be reached.
    offline: bool,
}

/// htmx fragment of the home page: the newest downloads that are not in the library yet.
async fn active(_: User, State(s): State<AppState>) -> Result<Response, AppError> {
    const MAX: usize = 5;
    let (held, _, errors) = tracked(&s.db).await?;
    // With no client set up there is an error too, but nothing is wrong.
    let offline = !errors.is_empty() && !ClientRow::enabled(&s.db).await?.is_empty();
    let mut items: Vec<_> = held.into_iter().filter_map(|(t, d)| Some((t, d.filter(|d| d.state == "downloading")?))).collect();
    items.sort_by_key(|(_, d)| std::cmp::Reverse(d.id));
    let more = items.len().saturating_sub(MAX);
    items.truncate(MAX);
    render(ActiveDownloads { items, more, offline })
}

#[derive(sqlx::FromRow)]
pub(crate) struct RecentImport {
    pub(crate) id: i64,
    pub(crate) mbid: String,
    pub(crate) title: String,
    pub(crate) artist_id: i64,
    pub(crate) artist: String,
}

/// The last `max` albums that got an import, newest first, each once.
pub(crate) async fn recent_imports(db: &PgPool, max: i64) -> Result<Vec<RecentImport>, sqlx::Error> {
    sqlx::query_as(
        "SELECT r.id, r.mbid::text AS mbid, r.title, a.id AS artist_id, a.name AS artist
         FROM (SELECT release_group_id, max(imported_at) AS at FROM downloads WHERE state = 'imported' AND imported_at IS NOT NULL
               GROUP BY release_group_id) d
         JOIN release_groups r ON r.id = d.release_group_id JOIN artists a ON a.id = r.artist_id
         ORDER BY d.at DESC, r.id DESC LIMIT $1",
    )
    .bind(max)
    .fetch_all(db)
    .await
}

/// The 50 newest downloads for MCP, with live progress from the clients. A filter (the page's syntax)
/// needs that live state, so it leaves out downloads no client holds any more.
pub(crate) async fn overview(db: &PgPool, filter: &str) -> anyhow::Result<serde_json::Value> {
    const MAX: usize = 50;
    let (held, gone, errors) = tracked(db).await?;
    let mut all: Vec<(Option<Torrent>, Option<DownloadRow>)> = if filter.trim().is_empty() {
        held.into_iter().map(|(t, d)| (Some(t), d)).chain(gone.into_iter().map(|d| (None, Some(d)))).collect()
    } else {
        let f = Filter::parse(filter);
        held.into_iter().filter(|(t, d)| f.matches(t, d.as_ref())).map(|(t, d)| (Some(t), d)).collect()
    };
    all.sort_by_key(|(_, d)| std::cmp::Reverse(d.as_ref().map(|d| d.id)));
    let found = all.len();
    let downloads: Vec<_> = all.iter().take(MAX).map(|(t, d)| describe(t.as_ref(), d.as_ref())).collect();
    Ok(serde_json::json!({ "found": found, "downloads": downloads, "errors": errors }))
}

fn describe(t: Option<&Torrent>, d: Option<&DownloadRow>) -> serde_json::Value {
    let mut out = serde_json::json!({});
    if let Some(d) = d {
        out = serde_json::json!({ "download_id": d.id, "album_id": d.album_id, "artist": d.artist, "album": d.album, "title": d.title,
                                  "state": d.state, "message": d.message, "added_at": d.added_at.to_rfc3339() });
    }
    if let Some(t) = t {
        out["client"] = serde_json::json!({ "name": t.client, "item": t.name, "status": t.status(), "progress_percent": t.percent(),
                                            "size": human_bytes(t.size), "speed": format!("{}/s", human_bytes(t.dlspeed)) });
        if !t.done() {
            out["client"]["time_left"] = human_eta(t.eta).into();
        }
    }
    out
}

/// What the page announces when an item gets there; empty while there is nothing to say.
fn news(t: Option<&Torrent>, d: Option<&DownloadRow>) -> &'static str {
    match (d.map(|d| d.state.as_str()), t) {
        (Some("imported"), _) => "imported",
        (Some("upgrade"), _) => "upgrade ready",
        (Some("review"), _) => "check the import",
        // Not one the user already dealt with, e.g. by retrying it.
        (Some("failed"), _) => d.filter(|d| d.needs_check).map_or("", |_| "failed"),
        (_, Some(t)) if t.status() == "Error" => "download error",
        (_, Some(t)) if t.done() => "download finished",
        (_, Some(_)) => "",
        (_, None) => "no longer in the download client",
    }
}

/// htmx fragment, polled every 3s by the page.
async fn list(_: User, State(s): State<AppState>, axum::extract::Query(lq): axum::extract::Query<ListQuery>) -> Result<Response, AppError> {
    let (all, mut gone, errors) = tracked(&s.db).await?;
    // A client that can't be reached may still hold them; with no client set up, none does.
    if errors.is_empty() || ClientRow::enabled(&s.db).await?.is_empty() {
        let now = chrono::Utc::now();
        gone.retain(|d| d.left_behind(now));
        gone.sort_by_key(|d| std::cmp::Reverse(d.id));
    } else {
        gone.clear();
    }
    let news = all
        .iter()
        .map(|(t, d)| (Some(t), d.as_ref()))
        .chain(gone.iter().map(|d| (None, Some(d))))
        .map(|(t, d)| {
            let (key, name) = match (d, t) {
                (Some(d), _) => (d.id.to_string(), format!("{} by {}", d.album, d.artist)),
                (None, Some(t)) => (format!("{}/{}", t.client, t.hash), t.name.clone()),
                (None, None) => Default::default(),
            };
            (key, name, news(t, d))
        })
        .collect();
    let count = |q: &str| {
        let f = Filter::parse(q);
        all.iter().filter(|(t, d)| f.matches(t, d.as_ref())).count()
    };
    let chips = [
        ("status:active", "Active"),
        ("status:done", "Done"),
        ("status:attention", "Needs attention"),
        ("import:waiting import:review import:failed", "Not imported"),
    ]
    .map(|(q, label)| (q, label, count(q)))
    .into();
    let total = all.len();
    let filter = Filter::parse(&lq.q);
    let mut torrents: Vec<_> = all.into_iter().filter(|(t, d)| filter.matches(t, d.as_ref())).collect();
    let (desc, key) = lq.sort.strip_prefix('-').map_or((false, lq.sort.as_str()), |k| (true, k));
    match key {
        "name" => torrents.sort_by_key(|(t, _)| t.name.to_lowercase()),
        "client" => torrents.sort_by(|a, b| a.0.client.cmp(&b.0.client)),
        "status" => torrents.sort_by_key(|(t, _)| t.status()),
        "progress" => torrents.sort_by(|a, b| a.0.progress.total_cmp(&b.0.progress)),
        "size" => torrents.sort_by_key(|(t, _)| t.size),
        "speed" => torrents.sort_by_key(|(t, _)| t.dlspeed),
        "eta" => torrents.sort_by_key(|(t, _)| t.eta),
        _ => {}
    }
    if desc {
        torrents.reverse();
    }
    render(DownloadsList { gone, torrents, news, chips, total, q: lq.q, sort: lq.sort, errors })
}

/// Items of every enabled client as (client id, item), plus "name: error" for clients that failed.
pub(crate) async fn all_items(db: &PgPool) -> anyhow::Result<(Vec<(i64, Torrent)>, Vec<String>)> {
    let mut jobs = tokio::task::JoinSet::new();
    for c in ClientRow::enabled(db).await? {
        let db = db.clone();
        jobs.spawn(async move {
            let items = async { c.connect().await?.items(&db, c.id).await }.await;
            (c, items)
        });
    }
    let (mut items, mut errors) = (Vec::new(), Vec::new());
    while let Some(done) = jobs.join_next().await {
        match done? {
            (c, Ok(found)) => items.extend(found.into_iter().map(|mut t| {
                t.client = c.name.clone();
                (c.id, t)
            })),
            (c, Err(e)) => errors.push(format!("{}: {e:#}", c.name)),
        }
    }
    errors.sort();
    // Clients answer in any order; keep the rows in place between polls.
    items.sort_by_key(|(client, _)| *client);
    Ok((items, errors))
}

/// The download's files on its client, as Zuppa sees them.
async fn content_path(db: &PgPool, id: i64) -> anyhow::Result<String> {
    Ok(client_item(db, id).await?.content_path)
}

/// The download as its client has it.
async fn client_item(db: &PgPool, id: i64) -> anyhow::Result<Torrent> {
    let client: Option<i64> = sqlx::query_scalar("SELECT client_id FROM downloads WHERE id = $1").bind(id).fetch_one(db).await?;
    let c = ClientRow::all(db).await?.into_iter().find(|c| Some(c.id) == client).context("its download client was removed")?;
    c.connect().await?.item(db, c.id, id).await?.with_context(|| format!("it is gone from {}", c.name))
}

#[derive(Template)]
#[template(path = "download_import.html")]
struct ImportPage {
    user: Option<User>,
    id: i64,
    name: String,
    album: String,
    upgrade: bool,
    files: Vec<Planned>,
    off: usize,
    renamed: usize,
    error: String,
}

/// Read-only: what "Import anyway" would do with a download's files; nothing is written.
async fn import_preview(user: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    preview_page(&s.db, user, id, &[]).await
}

/// The preview with the user's per-file choices applied (none on first view).
async fn preview_page(db: &PgPool, user: User, id: i64, choices: &[(String, String)]) -> Result<Response, AppError> {
    let album: String =
        sqlx::query_scalar("SELECT r.title FROM downloads d JOIN release_groups r ON r.id = d.release_group_id WHERE d.id = $1").bind(id).fetch_one(db).await?;
    let path = content_path(db, id).await;
    let plan = match &path {
        Ok(p) => plan_with(db, id, p, choices).await,
        Err(e) => Err(anyhow::anyhow!("{e:#}")),
    };
    let name = path.as_deref().ok().and_then(|p| std::path::Path::new(p).file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (upgrade, files, error) = match plan {
        Ok(p) => (p.upgrade, p.files, String::new()),
        Err(e) => (false, Vec::new(), format!("{e:#}")),
    };
    let off = files.iter().filter(|f| f.off).count();
    let renamed = files.iter().filter(|f| f.renamed.is_some()).count();
    render(ImportPage { user: Some(user), id, name, album, upgrade, files, off, renamed, error })
}

/// The user confirms a download whose files didn't look like the album: import it as that album,
/// leaving out the form's `skip:<file>` files. Shows the preview again if nothing would be imported.
async fn import_anyway(
    user: User,
    State(s): State<AppState>,
    Path(id): Path<i64>,
    axum::Form(choices): axum::Form<Vec<(String, String)>>,
) -> Result<Response, AppError> {
    let path = content_path(&s.db, id).await?;
    if !plan_with(&s.db, id, &path, &choices).await.is_ok_and(|p| !p.files.is_empty()) {
        return preview_page(&s.db, user, id, &choices).await;
    }
    // Spawned so that leaving the page can't stop it halfway.
    tokio::spawn(async move { finish(&s.db, id, &path, true, &choices).await }).await??;
    Ok(Redirect::to("/downloads").into_response())
}

/// Content path and plan of a finished download that waits for the user, for MCP. `skip` lists downloaded files to leave out.
async fn waiting_plan(db: &PgPool, id: i64, skip: &[String]) -> anyhow::Result<(String, Plan, Vec<(String, String)>)> {
    let row: Option<(String, String)> = sqlx::query_as("SELECT state, message FROM downloads WHERE id = $1").bind(id).fetch_optional(db).await?;
    let (state, message) = row.context("No download has this download_id")?;
    anyhow::ensure!(
        state == "review" || state == "failed" && message != "Ignored",
        "Only downloads in state review or failed (and not ignored) can be imported; this one is {state}"
    );
    let t = client_item(db, id).await?;
    anyhow::ensure!(t.done(), "It hasn't finished downloading");
    let mut plan = plan_import(db, id, &t.content_path, false).await?;
    if let Some(unknown) = skip.iter().find(|s| !plan.files.iter().any(|f| f.from == **s)) {
        anyhow::bail!("skip: {unknown} is not one of the download's files");
    }
    let choices: Vec<_> = skip.iter().map(|s| (format!("skip:{s}"), String::new())).collect();
    apply_choices(&mut plan, &choices)?;
    anyhow::ensure!(!plan.files.is_empty(), "Every file is skipped");
    Ok((t.content_path, plan, choices))
}

/// Same id = same files going to the same places with the same tag changes.
fn plan_id(plan: &Plan) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    (plan.rg, plan.upgrade).hash(&mut h);
    for f in &plan.files {
        (&f.from, &f.to, &f.target, &f.tags).hash(&mut h);
    }
    format!("{:016x}", h.finish())
}

/// What `import_previewed` would do; writes no files.
pub(crate) async fn preview_for_mcp(db: &PgPool, id: i64, skip: &[String]) -> anyhow::Result<serde_json::Value> {
    let (_, plan, _) = waiting_plan(db, id, skip).await?;
    let files: Vec<_> = plan
        .files
        .iter()
        .map(|f| {
            let tags: Vec<_> = f.tags.iter().map(|(tag, now, new)| serde_json::json!({ "tag": tag, "now": now, "new": new })).collect();
            serde_json::json!({ "from": f.from, "to": f.target.to_string_lossy(), "tag_changes": tags, "tagged_as_other_album": f.off, "renamed_because": f.renamed })
        })
        .collect();
    Ok(serde_json::json!({ "plan_id": plan_id(&plan), "album": plan.album, "upgrade": plan.upgrade, "files": files }))
}

/// Imports a download exactly as previewed: refuses if the plan is no longer the one `expected` names.
/// Returns the download's new state and message.
pub(crate) async fn import_previewed(db: &PgPool, id: i64, skip: &[String], expected: &str) -> anyhow::Result<(String, String)> {
    // One at a time: a repeated call must find the first one's result instead of importing twice.
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _lock = LOCK.lock().await;
    let (path, plan, choices) = waiting_plan(db, id, skip).await?;
    anyhow::ensure!(plan_id(&plan) == expected, "This isn't what the preview showed (or skip differs); preview the import again");
    finish(db, id, &path, true, &choices).await?;
    Ok(sqlx::query_as("SELECT state, message FROM downloads WHERE id = $1").bind(id).fetch_one(db).await?)
}

#[derive(serde::Deserialize)]
struct RemoveForm {
    #[serde(default)]
    delete_files: bool,
    /// Keep it as failed and "Ignored", so searches never pick this torrent again, for any album.
    #[serde(default)]
    ignore: bool,
    /// Leave it on the client, files included; Zuppa only forgets it.
    #[serde(default)]
    keep: bool,
}

async fn remove(user: User, State(s): State<AppState>, Path(id): Path<i64>, axum::Form(f): axum::Form<RemoveForm>) -> Result<Response, AppError> {
    let db = s.db.clone();
    // Spawned so that leaving the page can't stop it halfway.
    let done = tokio::spawn(async move {
        let seen = state_of(&db, id).await?.unwrap_or_default();
        forget(&db, id, &seen, f.keep, f.ignore, f.delete_files).await
    });
    back_or_why(user, &s.db, done.await?).await
}

/// Back to the Downloads page, which says why if the download was left alone.
async fn back_or_why(user: User, db: &PgPool, done: anyhow::Result<()>) -> Result<Response, AppError> {
    match done {
        Err(e) if e.is::<Refused>() => show(user, db, ListQuery::default(), e.to_string(), false).await,
        done => {
            done?;
            Ok(Redirect::to("/downloads").into_response())
        }
    }
}

/// None when the download is gone.
async fn state_of(db: &PgPool, id: i64) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT state FROM downloads WHERE id = $1").bind(id).fetch_optional(db).await
}

/// Whether the download still exists; refuses if it was imported or staged since the caller saw it in state `seen`.
/// The caller holds `IMPORTING`: an import may have finished while it waited for that.
async fn still_there(db: &PgPool, id: i64, seen: &str) -> anyhow::Result<bool> {
    let now = state_of(db, id).await?;
    if now.as_deref().is_some_and(|now| now != seen && matches!(now, "imported" | "upgrade")) {
        return refuse("This download finished importing in the meantime, so it was left as it is.");
    }
    Ok(now.is_some())
}

/// Takes a download off its client (optionally with its data, or not at all with `keep`) and forgets it, so auto-search may grab the album again;
/// with `ignore` it is kept as failed and "Ignored" instead, so that torrent is never sent again. Already imported library files are hardlinks and stay.
/// `seen` is its state when the user asked, see `still_there`.
pub(crate) async fn forget(db: &PgPool, id: i64, seen: &str, keep: bool, ignore: bool, delete_files: bool) -> anyhow::Result<()> {
    let _lock = IMPORTING.lock().await;
    if !still_there(db, id, seen).await? {
        return Ok(());
    }
    if keep {
        if let Some((c, _)) = client_of(db, id).await? {
            c.connect().await?.release(db, c.id, id).await?;
        }
    } else {
        take_off(db, id, delete_files).await?;
    }
    // After the client, so that an error there keeps the upgrade usable.
    delete_staged(db, id).await?;
    let sql =
        if ignore { "UPDATE downloads SET state = 'failed', message = 'Ignored', staged = '{}' WHERE id = $1" } else { "DELETE FROM downloads WHERE id = $1" };
    sqlx::query(sql).bind(id).execute(db).await?;
    Ok(())
}

/// Forgets the imports of an album whose files were deleted, or it would count as still being imported and never be
/// searched again. Does nothing while the album has files; uncertain matches don't count.
pub(crate) async fn forget_imported(db: &PgPool, album: i64) -> anyhow::Result<()> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM downloads WHERE release_group_id = $1 AND state = 'imported' AND NOT EXISTS
             (SELECT 1 FROM files WHERE coalesce(manual_release_group_id, release_group_id) = $1 AND match_confidence >= $2)",
    )
    .bind(album)
    .bind(library::review_below(db).await?)
    .fetch_all(db)
    .await?;
    for id in ids {
        // Its torrent stays and moves to the External torrents page, where it can be imported again.
        if let Err(e) = forget(db, id, "imported", true, false, false).await {
            tracing::warn!("releasing download {id} from its client: {e:#}");
            sqlx::query("DELETE FROM downloads WHERE id = $1 AND state = 'imported'").bind(id).execute(db).await?;
        }
    }
    Ok(())
}

/// Takes a download off its client, marks it failed (so its release is never picked again) and searches the album anew.
async fn retry(user: User, State(s): State<AppState>, Path(id): Path<i64>, axum::Form(f): axum::Form<RemoveForm>) -> Result<Response, AppError> {
    let db = s.db.clone();
    // Spawned so that leaving the page can't stop it halfway.
    let done = tokio::spawn(async move {
        let seen = state_of(&db, id).await?.unwrap_or_default();
        retry_search(&db, id, &seen, f.delete_files).await
    });
    back_or_why(user, &s.db, done.await?).await
}

/// Takes a download off its client, marks it failed so searches skip it, and searches its album again in the background.
/// `seen` is its state when the user asked, see `still_there`.
pub(crate) async fn retry_search(db: &PgPool, id: i64, seen: &str, delete_files: bool) -> anyhow::Result<()> {
    let _lock = IMPORTING.lock().await;
    if !still_there(db, id, seen).await? {
        return refuse("This download was removed in the meantime.");
    }
    take_off(db, id, delete_files).await?;
    delete_staged(db, id).await?;
    // One song the user picked: a search would get the whole album instead, so the song is downloaded again.
    if let Some((c, link)) = client_of(db, id).await?.filter(|(_, l)| ytdlp::single_song(l).is_some()) {
        sqlx::query("UPDATE downloads SET state = 'downloading', message = '', staged = '{}', added_at = now() WHERE id = $1").bind(id).execute(db).await?;
        return c.connect().await?.add(db, c.id, id, &link, None).await;
    }
    let album: i64 = sqlx::query_scalar(
        "UPDATE downloads SET state = 'failed', message = 'Retried with a new search', staged = '{}' WHERE id = $1 RETURNING release_group_id",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    let db = db.clone();
    tokio::spawn(async move {
        // Not `search_wanted`: it does nothing while another run is going.
        match search_album_now(&db, album).await {
            Ok(note) => tracing::info!("retrying download {id}: {note}"),
            Err(e) => tracing::warn!("retrying download {id}: {e:#}"),
        }
    });
    Ok(())
}

/// The client download `id` was sent to, and its link; None when that client was removed from Zuppa.
async fn client_of(db: &PgPool, id: i64) -> anyhow::Result<Option<(ClientRow, String)>> {
    let (client, link): (Option<i64>, String) = sqlx::query_as("SELECT client_id, link FROM downloads WHERE id = $1").bind(id).fetch_one(db).await?;
    Ok(ClientRow::all(db).await?.into_iter().find(|c| Some(c.id) == client).map(|c| (c, link)))
}

/// Removes download `id` from its client; a client removed from Zuppa has nothing left to cancel.
async fn take_off(db: &PgPool, id: i64, delete_files: bool) -> anyhow::Result<()> {
    if let Some((c, link)) = client_of(db, id).await? {
        c.connect().await?.remove(db, c.id, id, &link, delete_files).await?;
    }
    Ok(())
}

/// Checks the download clients every 30s and imports downloads that finished; searches wanted albums
/// every `search.interval_hours` when enabled, timed from the last automatic run so restarts and interval changes are respected.
pub fn start(db: PgPool) {
    let db3 = db.clone();
    tokio::spawn(async move {
        if let Err(e) = ytdlp::resume(&db3).await {
            tracing::warn!("resuming YouTube downloads: {e:#}");
        }
    });
    let db2 = db.clone();
    tokio::spawn(async move {
        loop {
            let hours = library::setting_num(&db2, SEARCH_HOURS, 6i64).await.unwrap_or(6).max(1);
            let last = library::setting(&db2, LAST_SEARCH).await.ok().flatten();
            let last = last.and_then(|l| chrono::DateTime::parse_from_rfc3339(&l).ok()).map(|l| l.to_utc());
            if search_due(last, hours, chrono::Utc::now()) {
                if let Err(e) = search_wanted(&db2, false, None, None).await {
                    tracing::warn!("searching wanted albums: {e:#}");
                }
                if let Err(e) = library::set_setting(&db2, LAST_SEARCH, &chrono::Utc::now().to_rfc3339()).await {
                    tracing::warn!("saving last search time: {e:#}");
                }
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
    tokio::spawn(async move {
        // Clients whose old `zuppa:<id>` tags are gone; nothing makes new ones.
        let mut cleaned = std::collections::HashSet::new();
        loop {
            if let Err(e) = drop_old_tags(&db, &mut cleaned).await {
                tracing::warn!("replacing old qBittorrent tags: {e:#}");
            }
            if let Err(e) = check(&db).await {
                tracing::warn!("checking downloads: {e:#}");
            }
            let secs = library::setting_num(&db, CHECK_SECS, 30u64).await.unwrap_or(30).max(5);
            tokio::time::sleep(Duration::from_secs(secs)).await;
        }
    });
}

pub(crate) const AUTO_SEARCH: &str = "search.auto";
pub(crate) const SEARCH_HOURS: &str = "search.interval_hours";
const LAST_SEARCH: &str = "search.last_run";

fn search_due(last: Option<chrono::DateTime<chrono::Utc>>, hours: i64, now: chrono::DateTime<chrono::Utc>) -> bool {
    last.is_none_or(|l| now - l >= chrono::Duration::hours(hours))
}

#[cfg(test)]
mod search_due_tests {
    use super::search_due;
    use chrono::{Duration, Utc};

    #[test]
    fn due() {
        let now = Utc::now();
        assert!(search_due(None, 6, now));
        assert!(!search_due(Some(now - Duration::hours(5)), 6, now));
        assert!(search_due(Some(now - Duration::hours(6)), 6, now));
    }
}

pub(crate) const CHECK_SECS: &str = "downloads.check_secs";

/// Monitored, released albums with no matched files and no download that's running, imported or waiting
/// for review (failed ones are retried): sends each one's best-scored result to a download client.
/// With "Upgrade until" set on the artist's quality profile, also albums whose worst file is below it: only a
/// result in a strictly better format is sent, and its import waits for the user to confirm.
/// `manual` skips the `search.auto` check; `artist`/`album` narrow the search (an album is searched even if unmonitored).
pub(crate) async fn search_wanted(db: &PgPool, manual: bool, artist: Option<i64>, album: Option<i64>) -> anyhow::Result<()> {
    // One run at a time: the 6h loop and a Settings save can both start one.
    static RUNNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let Ok(_running) = RUNNING.try_lock() else { return Ok(()) };
    if !manual && library::setting(db, AUTO_SEARCH).await?.as_deref() != Some("on") {
        return Ok(());
    }
    // Shows "searching" on the Wanted page while the album list is still being worked out.
    *PROGRESS.lock().unwrap() = Some((0, 0));
    let _clear = ClearProgress;
    let todo = to_search(db, artist, album, album.is_some()).await?;
    let total = todo.len();
    *PROGRESS.lock().unwrap() = Some((0, total));
    for (i, (id, title, _)) in todo.into_iter().enumerate() {
        match search_if_wanted(db, id, album.is_some()).await {
            Ok(Some(note)) => tracing::info!("auto search: {title}: {note}"),
            Ok(None) => {
                *PROGRESS.lock().unwrap() = Some((i + 1, total));
                continue;
            }
            Err(e) => tracing::warn!("auto search: {title}: {e:#}"),
        }
        *PROGRESS.lock().unwrap() = Some((i + 1, total));
        // Be gentle with indexers.
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
    Ok(())
}

/// Searches an album from the list of a `search_wanted` run; None when it was removed, grabbed or unmonitored since.
async fn search_if_wanted(db: &PgPool, id: i64, unmonitored: bool) -> anyhow::Result<Option<String>> {
    let Some((_, _, worst)) = to_search(db, None, Some(id), unmonitored).await?.pop() else { return Ok(None) };
    let quality = crate::settings::album_quality(db, id).await?;
    search_one(db, &quality, id, worst).await.map(Some)
}

/// What `search_wanted` searches, as (album, title, rank of its worst file; None = not an upgrade).
/// `unmonitored`, for an album the user asked for, includes albums that aren't monitored and those with only unsure matches.
/// Otherwise unsure matches hold an album back: every file matched by name is one until it is reviewed.
async fn to_search(db: &PgPool, artist: Option<i64>, album: Option<i64>, unmonitored: bool) -> anyhow::Result<Vec<(i64, String, Option<usize>)>> {
    let wanted: Vec<(i64, String)> = sqlx::query_as(
        "SELECT r.id, r.title FROM release_groups r
         WHERE (r.monitored OR $3) AND ($1::bigint IS NULL OR r.artist_id = $1) AND ($2::bigint IS NULL OR r.id = $2)
           AND r.first_release_date <> '' AND r.first_release_date <= to_char(now(), 'YYYY-MM-DD')
           AND NOT EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id AND (NOT $3 OR f.match_confidence >= $4))
           AND NOT EXISTS (SELECT 1 FROM downloads d WHERE d.release_group_id = r.id AND d.state <> 'failed')
         ORDER BY r.id",
    )
    .bind(artist)
    .bind(album)
    .bind(unmonitored)
    .bind(library::review_below(db).await?)
    .fetch_all(db)
    .await?;
    let have: Vec<(i64, String, Option<i64>)> = sqlx::query_as(
        "SELECT r.id, r.title, a.quality_profile_id FROM release_groups r JOIN artists a ON a.id = r.artist_id
         JOIN quality_profiles p ON p.id = a.quality_profile_id AND p.upgrade_until IS NOT NULL
         WHERE (r.monitored OR $3) AND ($1::bigint IS NULL OR r.artist_id = $1) AND ($2::bigint IS NULL OR r.id = $2)
           AND EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id)
           AND NOT EXISTS (SELECT 1 FROM downloads d WHERE d.release_group_id = r.id AND d.state IN ('downloading', 'review', 'upgrade'))
         ORDER BY r.id",
    )
    .bind(artist)
    .bind(album)
    .bind(unmonitored)
    .fetch_all(db)
    .await?;
    let profiles = crate::settings::qualities(db).await?;
    // Only an install without any profile has artists without one.
    let none = crate::settings::default_quality(db).await?;
    let quality = |profile: Option<i64>| profile.and_then(|p| profiles.get(&p)).unwrap_or(&none);
    let mut todo: Vec<_> = wanted.into_iter().map(|(id, t)| (id, t, None)).collect();
    for (id, title, profile) in have {
        let q = quality(profile);
        if let (Some(cutoff), Some(worst)) = (q.cutoff(), album_rank(db, q, id).await?)
            && worst > cutoff
        {
            todo.push((id, title, Some(worst)));
        }
    }
    Ok(todo)
}

/// (albums searched, albums to search) while a `search_wanted` run is going.
pub(crate) static PROGRESS: std::sync::Mutex<Option<(usize, usize)>> = std::sync::Mutex::new(None);

struct ClearProgress;

impl Drop for ClearProgress {
    fn drop(&mut self) {
        *PROGRESS.lock().unwrap() = None;
    }
}

/// Searches one album now (the Wanted page's "Find it"), as an upgrade if it has files below the profile's target.
pub(crate) async fn search_album_now(db: &PgPool, id: i64) -> anyhow::Result<String> {
    let busy: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM downloads WHERE release_group_id = $1 AND state IN ('downloading', 'review', 'upgrade'))")
            .bind(id)
            .fetch_one(db)
            .await?;
    if busy {
        return Ok("Already downloading or waiting for you on the Downloads page".into());
    }
    let quality = crate::settings::album_quality(db, id).await?;
    let mut worst = None;
    // Only unsure matches: searched as if it had no files.
    if !library::sure_files(db, id).await?.is_empty() {
        match (quality.cutoff(), album_rank(db, &quality, id).await?) {
            (Some(c), Some(w)) if w > c => worst = Some(w),
            _ => return Ok("Its files already meet your quality profile".into()),
        }
    }
    search_one(db, &quality, id, worst).await
}

/// Searches one album, sends its best usable result, and saves what happened in plain words on the album.
async fn search_one(db: &PgPool, quality: &crate::sources::torznab::Quality, id: i64, worst: Option<usize>) -> anyhow::Result<String> {
    let (results, errors) = library::search_album(db, id).await?;
    let (failed, failed_hashes): (Vec<String>, Vec<String>) =
        sqlx::query_as::<_, (String, String)>("SELECT link, hash FROM downloads WHERE state = 'failed' AND (release_group_id = $1 OR message = 'Ignored')")
            .bind(id)
            .fetch_all(db)
            .await?
            .into_iter()
            .unzip();
    let total = results.len();
    let rejected = results.iter().find_map(|(s, r)| s.as_ref().err().map(|why| (r.title.clone(), why.clone())));
    // Scored means allowed by the artist's quality profile (see torznab::score); skip releases
    // that already failed for this album, and torrents ignored for any album.
    let usable = results
        .into_iter()
        .filter(|(_, r)| !failed.contains(&r.link))
        // An upgrade must be strictly better than the album's worst file.
        .filter(|(_, r)| worst.is_none_or(|w| quality.detect(&r.title).is_some_and(|f| quality.rank(f) < w)))
        .filter_map(|(score, r)| score.ok().map(|_| r));
    let mut sent = None;
    for r in usable {
        // Another indexer lists the same torrent under another link; only its hash shows that.
        sent = match library::send_unless(db, id, &r.title, &r.link, &failed_hashes).await {
            Ok(true) => Some(format!("Sent “{}”", r.title)),
            Ok(false) => continue,
            Err(e) => Some(format!("Found “{}” but sending it failed: {e:#}", r.title)),
        };
        break;
    }
    let note = match sent {
        Some(note) => note,
        None if errors.iter().any(|e| e == library::NO_FIT) => library::NO_FIT.into(),
        None => nothing_usable(total, rejected.as_ref().map(|(t, w)| (t.as_str(), w.as_str())), worst.is_some(), errors.len()),
    };
    sqlx::query("UPDATE release_groups SET last_search_at = now(), last_search_note = $2 WHERE id = $1").bind(id).bind(&note).execute(db).await?;
    Ok(note)
}

/// Why a search sent nothing, for people: how many results, and the best one's reason for rejection.
fn nothing_usable(total: usize, best_rejected: Option<(&str, &str)>, upgrade: bool, failed_sources: usize) -> String {
    let plural = |n: usize, w: &str| format!("{n} {w}{}", if n == 1 { "" } else { "s" });
    let mut note = match (total, best_rejected) {
        (0, _) => "No results found".to_string(),
        (n, _) if upgrade => format!("{}, none better than your current files", plural(n, "result")),
        (n, Some((t, why))) => format!("{}, none usable. Closest: “{t}”: {why}", plural(n, "result")),
        (n, None) => format!("{}, all already tried and failed", plural(n, "result")),
    };
    if failed_sources > 0 {
        note += &format!(" ({} couldn't be reached)", plural(failed_sources, "source"));
    }
    note
}

/// Rank of the album's worst file in the profile (0 = best); None if it has no files or one isn't rescanned yet.
/// Unsure matches don't count: Replace keeps them, so they would ask for the same upgrade forever.
pub(crate) async fn album_rank(db: &PgPool, q: &crate::sources::torznab::Quality, album: i64) -> anyhow::Result<Option<usize>> {
    let files: Vec<(String, Option<i32>, Option<i32>)> =
        sqlx::query_as("SELECT format, bitrate, bit_depth FROM files WHERE release_group_id = $1 AND match_confidence >= $2")
            .bind(album)
            .bind(library::review_below(db).await?)
            .fetch_all(db)
            .await?;
    let mut worst = None;
    for (ext, br, bd) in &files {
        let Some(f) = q.file_format(ext, *br, *bd) else { return Ok(None) };
        worst = worst.max(Some(q.rank(f)));
    }
    Ok(worst)
}

async fn drop_old_tags(db: &PgPool, cleaned: &mut std::collections::HashSet<i64>) -> anyhow::Result<()> {
    for c in ClientRow::enabled(db).await? {
        if cleaned.contains(&c.id) {
            continue;
        }
        // One client being down must not hold up the others; it is tried again at the next check.
        match async { c.connect().await?.drop_old_tags(db, c.id).await }.await {
            Ok(()) => _ = cleaned.insert(c.id),
            Err(e) => tracing::warn!("replacing old tags on {}: {e:#}", c.name),
        }
    }
    Ok(())
}

async fn check(db: &PgPool) -> anyhow::Result<()> {
    let (items, errors) = all_items(db).await?;
    for e in errors {
        tracing::warn!("download client {e}");
    }
    let waiting: Vec<(i64, Option<i64>)> = sqlx::query_as("SELECT id, client_id FROM downloads WHERE state = 'downloading'").fetch_all(db).await?;
    for (client, t) in items {
        match t.download_id {
            // Match the client too: a torrent can match a download whose client was removed.
            Some(id) if t.done() && waiting.contains(&(id, Some(client))) => finish(db, id, &t.content_path, false, &[]).await?,
            _ => {}
        }
    }
    Ok(())
}

/// Imports one download and saves the outcome in its row. Does nothing if it was imported or staged meanwhile.
pub(crate) async fn finish(db: &PgPool, id: i64, content_path: &str, force: bool, choices: &[(String, String)]) -> anyhow::Result<()> {
    let _lock = IMPORTING.lock().await;
    let row: Option<(String, String)> = sqlx::query_as("SELECT state, message FROM downloads WHERE id = $1").bind(id).fetch_optional(db).await?;
    let Some((old, said)) = row.filter(|(s, _)| matches!(s.as_str(), "downloading" | "review" | "failed")) else { return Ok(()) };
    let (state, message) = match import(db, id, content_path, force, choices).await {
        Ok(Ok((msg, true))) => ("upgrade", msg),
        Ok(Ok((msg, false))) => ("imported", msg),
        Ok(Err(why)) => ("review", why),
        // Keeps its state, so that `check` tries a downloading one again until the drive is back; told only once.
        Err(e) if e.is::<library::RootGone>() => {
            let message = format!("Import is waiting: {e:#}");
            if message == said {
                return Ok(());
            }
            (old.as_str(), message)
        }
        Err(e) => ("failed", format!("{e:#}")),
    };
    record(db, id, state, message).await?;
    // The library, or the staged upgrade, has its own links to these files now, and nobody seeds them.
    let link: String = sqlx::query_scalar("SELECT link FROM downloads WHERE id = $1").bind(id).fetch_one(db).await?;
    if matches!(state, "imported" | "upgrade")
        && ytdlp::parse_link(&link).is_some()
        && let Err(e) = ytdlp::remove(db, id).await
    {
        tracing::warn!("cleaning up download {id}: {e:#}");
    }
    Ok(())
}

/// Saves why a download that Zuppa runs itself never finished, unless the user took it off meanwhile.
pub(crate) async fn download_failed(db: &PgPool, id: i64, why: String) -> anyhow::Result<()> {
    let _lock = IMPORTING.lock().await;
    if state_of(db, id).await?.as_deref() == Some("downloading") { record(db, id, "failed", why).await } else { Ok(()) }
}

/// Saves what became of a download and tells everyone who cares.
async fn record(db: &PgPool, id: i64, state: &str, message: String) -> anyhow::Result<()> {
    tracing::info!("download {id}: {state}: {message}");
    sqlx::query("UPDATE downloads SET state = $2, message = $3, imported_at = CASE WHEN $2 = 'imported' THEN now() ELSE imported_at END WHERE id = $1")
        .bind(id)
        .bind(state)
        .bind(&message)
        .execute(db)
        .await?;
    if state == "imported" {
        crate::jobs::enqueue_once(db, "library_scan", serde_json::Value::Null).await?;
        crate::notify::library_changed(db);
    }
    let rg: i64 = sqlx::query_scalar("SELECT release_group_id FROM downloads WHERE id = $1").bind(id).fetch_one(db).await?;
    let (artist, album) = library::album_names(db, rg).await?;
    let (event, title) = match state {
        "imported" => ("imported", "Imported"),
        "upgrade" => ("upgrade", "Upgrade ready"),
        "review" => ("attention", "Check download"),
        "downloading" => ("attention", "Import waiting"),
        _ => ("attention", "Download failed"),
    };
    crate::notify::send(db, event, format!("{title}: {artist} – {album}"), message);
    Ok(())
}

/// Imports the files uploaded to `dir` as `album`. The user picked it, so other album tags don't hold them back.
/// With `replace`, an album that has files gets them staged as an upgrade; without, they join the files it has.
/// Returns the state and message; on an error nothing is kept.
pub(crate) async fn import_upload(db: &PgPool, album: i64, title: &str, dir: &str, replace: bool) -> anyhow::Result<(&'static str, String)> {
    let _lock = IMPORTING.lock().await;
    // 'failed' until it's done, so a crash halfway can't leave a row that keeps searches off the album.
    let id: i64 = sqlx::query_scalar("INSERT INTO downloads (release_group_id, title, state) VALUES ($1, $2, 'failed') RETURNING id")
        .bind(album)
        .bind(title)
        .fetch_one(db)
        .await?;
    let placed = async { place(db, id, plan_import(db, id, dir, !replace).await?).await }.await;
    match placed {
        Ok((message, upgrade)) => {
            let state = if upgrade { "upgrade" } else { "imported" };
            record(db, id, state, message.clone()).await?;
            Ok((state, message))
        }
        Err(e) => {
            sqlx::query("DELETE FROM downloads WHERE id = $1").bind(id).execute(db).await?;
            Err(e)
        }
    }
}

/// One downloaded file and where importing puts it.
pub(crate) struct Planned {
    from: String,
    /// Where it is linked: the library target, or the staging folder for an upgrade.
    to: PathBuf,
    target: PathBuf,
    /// (tag, current, new) fixes to album and album artist.
    tags: Vec<(&'static str, String, String)>,
    /// Not tagged as this album.
    off: bool,
    /// Why `target` isn't the plain template name: it would have clashed with another file.
    renamed: Option<String>,
}

/// What importing a download would do, before anything is written.
struct Plan {
    rg: i64,
    album: String,
    upgrade: bool,
    stage: PathBuf,
    files: Vec<Planned>,
}

/// (disc, track) of a download that is a single song.
async fn song_of(db: &PgPool, id: i64) -> sqlx::Result<Option<(i32, i32)>> {
    let link: String = sqlx::query_scalar("SELECT link FROM downloads WHERE id = $1").bind(id).fetch_one(db).await?;
    Ok(ytdlp::single_song(&link))
}

/// `plan_import` with the user's choices from the import preview applied.
async fn plan_with(db: &PgPool, id: i64, content_path: &str, choices: &[(String, String)]) -> anyhow::Result<Plan> {
    // One song joins the album's files instead of replacing them all.
    let mut plan = plan_import(db, id, content_path, song_of(db, id).await?.is_some()).await?;
    if !choices.is_empty() {
        apply_choices(&mut plan, choices)?;
    }
    Ok(plan)
}

/// Drops files the user skipped on the import preview.
fn apply_choices(plan: &mut Plan, choices: &[(String, String)]) -> anyhow::Result<()> {
    plan.files.retain(|f| !choices.iter().any(|(n, _)| n.strip_prefix("skip:") == Some(f.from.as_str())));
    // Staging names carry the file's position.
    for (i, f) in plan.files.iter_mut().enumerate() {
        let name = f.target.file_name().context("no file name")?.to_string_lossy();
        f.to = if plan.upgrade { plan.stage.join(format!("{i:03}-{name}")) } else { f.target.clone() };
    }
    Ok(())
}

/// Reads the download's audio files and works out each one's library path and tag fixes; writes nothing.
/// Files for an album that already has some are an upgrade, unless `add` puts them next to those.
// shortcut: qBittorrent's paths are used as Zuppa sees them; both containers must mount downloads at the same path.
async fn plan_import(db: &PgPool, id: i64, content_path: &str, add: bool) -> anyhow::Result<Plan> {
    let (rg, artist, album, mbid, mut date): (i64, String, String, String, String) = sqlx::query_as(
        "SELECT r.id, a.name, r.title, r.mbid::text, r.first_release_date
         FROM downloads d JOIN release_groups r ON r.id = d.release_group_id JOIN artists a ON a.id = r.artist_id WHERE d.id = $1",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    // The artist listing leaves some dates out and the background fill may not have reached this album yet.
    if date.is_empty() {
        match crate::metadata::release_group_date(db, &mbid.parse()?).await {
            Ok(d) if !d.is_empty() => {
                sqlx::query("UPDATE release_groups SET first_release_date = $1 WHERE id = $2").bind(&d).bind(rg).execute(db).await?;
                date = d;
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("Could not fetch the release date of {album}, importing without a year: {e:#}"),
        }
    }
    let root = root_dir(db, id).await?;
    let upgrade = !add && sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM files WHERE release_group_id = $1)").bind(rg).fetch_one(db).await?;
    let stage = staging_dir(db, id).await?;
    let stage2 = stage.clone();
    let template = library::setting(db, "library.rename_template").await?.unwrap_or_else(|| library::DEFAULT_TEMPLATE.into());
    let media: Vec<(i32, Option<String>)> =
        sqlx::query_as("SELECT DISTINCT disc, format FROM tracks WHERE release_group_id = $1").bind(rg).fetch_all(db).await?;
    let src = PathBuf::from(content_path);
    let album2 = album.clone();
    let files = tokio::task::spawn_blocking(move || {
        let mut files = Vec::new();
        if src.is_dir() {
            library::walk(&src, &mut files).with_context(|| format!("reading {}", src.display()))?;
        } else {
            let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            if library::AUDIO.contains(&ext.as_str()) {
                files.push((src.to_str().context("non-UTF-8 path")?.to_owned(), 0, ext));
            }
        }
        anyhow::ensure!(!files.is_empty(), "no audio files in {}", src.display());
        let tagged: Vec<_> = files
            .into_iter()
            .map(|(p, _, ext)| {
                let t = library::read_tags(p.as_ref());
                (p, ext, t)
            })
            .collect();
        plan_files(tagged, &root, &stage, &template, &artist, &album2, &mbid, &date, upgrade, &media)
    })
    .await??;
    Ok(Plan { rg, album, upgrade, stage: stage2, files })
}

/// The pure part of `plan_import`: (path, extension, tags) of each file → where it goes and what tags change.
#[allow(clippy::too_many_arguments)]
fn plan_files(
    tagged: Vec<(String, String, library::Tags)>,
    root: &std::path::Path,
    stage: &std::path::Path,
    template: &str,
    artist: &str,
    album: &str,
    mbid: &str,
    date: &str,
    upgrade: bool,
    media: &[(i32, Option<String>)],
) -> anyhow::Result<Vec<Planned>> {
    // Disc count from MusicBrainz, or from the files' tags when the tracklist isn't cached.
    let discs = media.len().max(tagged.iter().filter_map(|(_, _, t)| t.disc).max().unwrap_or(1) as usize) as i32;
    let render = |t: &library::Tags, ext: &str, track: i32, title: &str| {
        let disc = t.disc.unwrap_or(1);
        let format = media.iter().find(|(d, _)| *d == disc).and_then(|(_, f)| f.as_deref());
        let medium = library::medium(discs, format, disc);
        let fields = PathFields { artist, album, year: date.get(..4).unwrap_or(""), disc, track, title, medium: &medium };
        root.join(library::render_path(template, &fields, ext))
    };
    let stem = |p: &str| std::path::Path::new(p).file_stem().and_then(|s| s.to_str()).unwrap_or("").to_owned();
    // 1. Missing track numbers come from the file name ("03 - Numb.mp3").
    let targets: Vec<PathBuf> = tagged
        .iter()
        .map(|(p, ext, t)| {
            let s = stem(p);
            render(t, ext, t.track.or_else(|| leading_number(&s)).unwrap_or(0), t.title.as_deref().unwrap_or(&s))
        })
        .collect();
    // An upgrade may land on the album's old paths; Replace checks those when it runs.
    let clashes = |i: usize, t: &PathBuf| targets.iter().enumerate().any(|(j, u)| j != i && u == t) || (!upgrade && t.exists());
    let mut taken = std::collections::HashSet::new();
    let mut plan = Vec::new();
    for (i, (p, ext, t)) in tagged.into_iter().enumerate() {
        let mut target = targets[i].clone();
        let mut renamed = None;
        // 2. Clashing files use their downloaded file name as the title, which is unique within a folder.
        if clashes(i, &target) {
            let s = stem(&p);
            // Without the leading number, which the template already writes.
            let title = s.trim_start_matches(|c: char| c.is_ascii_digit()).trim_start_matches([' ', '-', '.', '_']);
            target = render(&t, &ext, t.track.or_else(|| leading_number(&s)).unwrap_or(0), if title.is_empty() { &s } else { title });
            renamed = Some("named after the downloaded file".to_owned());
        }
        // 3. Still taken: number it.
        let base = target.clone();
        let mut n = 1;
        while taken.contains(&target) || (!upgrade && target.exists()) {
            n += 1;
            let name = format!("{} ({n}).{ext}", base.file_stem().and_then(|s| s.to_str()).unwrap_or(""));
            target = base.with_file_name(name);
            renamed = Some(format!("numbered ({n}), another file has the same name"));
        }
        taken.insert(target.clone());
        let name = target.file_name().context("no file name")?.to_string_lossy();
        let to = if upgrade { stage.join(format!("{:03}-{name}", plan.len())) } else { target.clone() };
        let tags = [("Album artist", &t.album_artist, artist), ("Album", &t.album, album)]
            .into_iter()
            .filter(|(_, cur, new)| cur.as_deref() != Some(*new))
            .map(|(k, cur, new)| (k, cur.clone().unwrap_or_default(), new.to_owned()))
            .collect();
        plan.push(Planned { off: !belongs(&t, album, mbid), from: p, to, target, tags, renamed });
    }
    Ok(plan)
}

/// "03 - Numb" → 3; the track number a file name starts with, if any.
pub(crate) fn leading_number(stem: &str) -> Option<i32> {
    let digits: String = stem.trim_start().chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok().filter(|&n| n > 0 && digits.len() <= 3)
}

/// Hardlinks the download's audio files into the library under the rename template, so the torrent keeps
/// seeding. Ok(Err(why)) = not imported because the files don't look like the album (unless `force`).
/// When the album already has files it's an upgrade: the files go to a staging folder instead and wait
/// for Replace (Ok(Ok((msg, true)))), so the library is never touched without confirmation.
async fn import(db: &PgPool, id: i64, content_path: &str, force: bool, choices: &[(String, String)]) -> anyhow::Result<Result<(String, bool), String>> {
    let plan = plan_with(db, id, content_path, choices).await?;
    let (files, album) = (&plan.files, &plan.album);
    anyhow::ensure!(!files.is_empty(), "every file was skipped");
    let off = files.iter().filter(|f| f.off).count();
    if !force && off > 0 {
        return Ok(Err(format!("{off} of {} files are not tagged as {album}", files.len())));
    }
    if let Some((disc, track)) = song_of(db, id).await?.filter(|_| !force) {
        let there: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM files WHERE release_group_id = $1 AND coalesce(disc, 1) = $2 AND track = $3)")
            .bind(plan.rg)
            .bind(disc)
            .bind(track)
            .fetch_one(db)
            .await?;
        if there {
            return Ok(Err(format!("{album} already has this song; importing it keeps both files")));
        }
    }
    // Auto-renamed paths wait for the user to check them on the import preview.
    let renamed = files.iter().filter(|f| f.renamed.is_some()).count();
    if !force && renamed > 0 {
        return Ok(Err(format!("{renamed} files would have had the same name and were renamed; check the new names before importing")));
    }
    Ok(Ok(place(db, id, plan).await?))
}

/// Carries out a plan. Returns the message and whether it was staged as an upgrade.
async fn place(db: &PgPool, id: i64, Plan { rg, upgrade, stage, files, .. }: Plan) -> anyhow::Result<(String, bool)> {
    let roots = library::mounted_roots(db).await?;
    let (msg, staged, targets) = tokio::task::spawn_blocking(move || {
        if upgrade {
            // Left by an import that was cut off; one waiting for Replace never gets here (see `finish`).
            match std::fs::remove_dir_all(&stage) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e).with_context(|| format!("deleting {}", stage.display())),
                _ => {}
            }
        }
        link_all(&files, &roots)?;
        let dir = files[0].target.parent().map(|d| d.display().to_string()).unwrap_or_default();
        let msg = if upgrade { format!("Upgrade ready: {} files for {dir}", files.len()) } else { format!("{} files imported to {dir}", files.len()) };
        let s = |p: &PathBuf| p.to_string_lossy().into_owned();
        let (staged, targets) = files.iter().map(|f| (s(&f.to), s(&f.target))).unzip::<_, _, Vec<_>, Vec<_>>();
        anyhow::Ok((msg, staged, targets))
    })
    .await??;
    if upgrade {
        sqlx::query("UPDATE downloads SET staged = $2, targets = $3 WHERE id = $1").bind(id).bind(&staged).bind(&targets).execute(db).await?;
    } else {
        pin(db, &targets, rg).await?;
    }
    Ok((msg, upgrade))
}

/// Links each planned file to `to` and fixes its tags. On any error the files linked so far are removed
/// again, so a retried import doesn't find them in the way and number its copies "(2)", "(3)", ...
fn link_all(files: &[Planned], roots: &[String]) -> anyhow::Result<()> {
    let mut made = Vec::new();
    let res = (|| {
        for f in files {
            let dir = f.to.parent().context("no parent folder")?;
            library::create_folder(roots, dir)?;
            // Hardlink so the torrent keeps seeding; copy when downloads and library are on different filesystems.
            match std::fs::hard_link(&f.from, &f.to) {
                // Never copy over a file: it may be a hardlink to this very download, and the copy would empty both.
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => anyhow::bail!("{} already exists", f.to.display()),
                Err(_) => {
                    // Created first, so a copy that fails halfway is removed below, but never a file that was already there.
                    std::fs::File::create_new(&f.to).with_context(|| format!("creating {}", f.to.display()))?;
                    made.push(&f.to);
                    std::fs::copy(&f.from, &f.to).with_context(|| format!("copying {} to {}", f.from, f.to.display()))?;
                }
                Ok(()) => made.push(&f.to),
            }
            // Fix album and album artist to the MusicBrainz names; apply_one writes to a copy, so the torrent's stays as it was.
            if !f.tags.is_empty() {
                let row = library::PreviewRow { from: f.to.to_string_lossy().into_owned(), to: None, tags: f.tags.clone(), confidence: 1.0 };
                library::apply_one(&row, roots).with_context(|| format!("tagging {}", f.to.display()))?;
            }
        }
        anyhow::Ok(())
    })();
    if res.is_err() {
        // Only our own links/copies: the plan never targets an existing file, so nothing of the user's goes.
        for p in made {
            if let Err(e) = std::fs::remove_file(p) {
                tracing::warn!("removing {} after a failed import: {e}", p.display());
            }
        }
    }
    res
}

/// A file belongs to the album when its MusicBrainz release-group tag is that album,
/// or its album tag names it (ignoring case, accents and punctuation).
pub(crate) fn belongs(t: &library::Tags, album: &str, mbid: &str) -> bool {
    t.mb_release_group_id.as_deref().is_some_and(|g| g.eq_ignore_ascii_case(mbid)) || t.album.as_deref().is_some_and(|a| words(a) == words(album))
}

/// "1.2 GB"-style size.
pub fn human_bytes(b: i64) -> String {
    let mut v = b as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if v < 1024.0 {
            return format!("{v:.1} {unit}");
        }
        v /= 1024.0;
    }
    format!("{v:.1} TB")
}

/// "1h 05m"-style ETA; qBittorrent sends 8640000 for unknown.
pub fn human_eta(secs: i64) -> String {
    match secs {
        s if !(0..8_640_000).contains(&s) => "∞".into(),
        s if s >= 3600 => format!("{}h {:02}m", s / 3600, s % 3600 / 60),
        s => format!("{}m {:02}s", s / 60, s % 60),
    }
}

/// A Downloads page query, e.g. `floyd status:error status:stalled -import:imported size:>1gb`.
/// Plain words match name, album or artist; `key:value` terms check one field; a leading `-` excludes.
/// Terms are ANDed, except that repeating a key ORs its values.
struct Filter(Vec<Term>);

struct Term {
    neg: bool,
    key: Option<String>,
    val: String,
}

const KEYS: &[&str] = &["name", "artist", "album", "client", "status", "import", "size", "progress", "speed"];

impl Filter {
    fn parse(q: &str) -> Self {
        // Split on whitespace outside double quotes.
        let (mut words, mut cur, mut quoted) = (Vec::new(), String::new(), false);
        for c in q.chars() {
            match c {
                '"' => quoted = !quoted,
                c if c.is_whitespace() && !quoted => words.extend((!cur.is_empty()).then(|| std::mem::take(&mut cur))),
                c => cur.push(c),
            }
        }
        words.extend((!cur.is_empty()).then_some(cur));
        Self(
            words
                .into_iter()
                .filter_map(|w| {
                    let w = w.to_lowercase();
                    let (neg, w) = match w.strip_prefix('-') {
                        Some(rest) if !rest.is_empty() => (true, rest.to_owned()),
                        _ => (false, w),
                    };
                    let term = match w.split_once(':') {
                        Some((k, v)) if KEYS.contains(&k) && !v.is_empty() => Term { neg, key: Some(k.into()), val: v.into() },
                        _ => Term { neg, key: None, val: w },
                    };
                    (!term.val.is_empty()).then_some(term)
                })
                .collect(),
        )
    }

    fn matches(&self, t: &Torrent, d: Option<&DownloadRow>) -> bool {
        let mut groups: HashMap<&str, bool> = HashMap::new();
        for term in &self.0 {
            let hit = term.hit(t, d);
            match (&term.key, term.neg) {
                (_, true) if hit => return false,
                (_, true) => {}
                (None, false) if !hit => return false,
                (None, false) => {}
                (Some(k), false) => *groups.entry(k).or_default() |= hit,
            }
        }
        groups.values().all(|v| *v)
    }
}

impl Term {
    fn hit(&self, t: &Torrent, d: Option<&DownloadRow>) -> bool {
        let has = |s: &str| s.to_lowercase().contains(&self.val);
        let v = self.val.as_str();
        match self.key.as_deref() {
            None => has(&t.name) || d.is_some_and(|d| has(&d.album) || has(&d.artist)),
            Some("name") => has(&t.name),
            Some("artist") => d.is_some_and(|d| has(&d.artist)),
            Some("album") => d.is_some_and(|d| has(&d.album)),
            Some("client") => has(&t.client),
            Some("status") => match v {
                "done" => t.done(),
                "active" => !t.done(),
                "attention" => t.status() == "Error" || d.is_some_and(|d| matches!(d.state.as_str(), "review" | "failed")),
                _ => t.status().to_lowercase().starts_with(v),
            },
            Some("import") => match d {
                None => v == "none",
                Some(d) => match d.state.as_str() {
                    s @ ("imported" | "upgrade" | "failed" | "review") => s == v,
                    _ => v == "waiting",
                },
            },
            Some("size") => compare(v, t.size as f64, true),
            Some("speed") => compare(v, t.dlspeed as f64, true),
            Some("progress") => compare(v, t.percent() as f64, false),
            _ => false,
        }
    }
}

/// `>1.5gb`, `<=50`, `0`: compares `x` to the number; `bytes` allows kb/mb/gb/tb (1024-based) suffixes.
/// A value that does not parse matches nothing.
fn compare(v: &str, x: f64, bytes: bool) -> bool {
    let (op, n) = [">=", "<=", ">", "<", "="].iter().find_map(|op| Some((*op, v.strip_prefix(op)?))).unwrap_or(("=", v));
    let n = n.trim_end_matches(['%', '/', 's']);
    let (num, mult) = match n.find(|c: char| c.is_ascii_alphabetic()) {
        Some(i) if bytes => {
            let mult = match n[i..].trim_end_matches('b') {
                "" => 1.0,
                "k" => 1024.0,
                "m" => 1024f64.powi(2),
                "g" => 1024f64.powi(3),
                "t" => 1024f64.powi(4),
                _ => return false,
            };
            (&n[..i], mult)
        }
        Some(_) => return false,
        None => (n, 1.0),
    };
    let Ok(num) = num.parse::<f64>() else { return false };
    let n = num * mult;
    match op {
        ">=" => x >= n,
        "<=" => x <= n,
        ">" => x > n,
        "<" => x < n,
        // Equality on sizes within 1%, since they are shown rounded.
        _ => {
            if bytes {
                (x - n).abs() <= n * 0.01
            } else {
                x == n
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::library::Tags;

    /// A file that can't be tagged (all zeros, as from an unwritten torrent) fails the import and
    /// takes the files already linked with it, leaving the sources alone.
    #[test]
    fn link_all_removes_its_files_on_failure() {
        let dir = std::env::temp_dir().join(format!("zuppa-link-{}", std::process::id()));
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.mp3"), b"a").unwrap();
        std::fs::write(src.join("b.mp3"), [0u8; 4096]).unwrap();
        let f = |name: &str, tags: Vec<(&'static str, String, String)>| super::Planned {
            from: src.join(name).to_string_lossy().into_owned(),
            to: dir.join("lib").join(name),
            target: dir.join("lib").join(name),
            tags,
            off: false,
            renamed: None,
        };
        let files = [f("a.mp3", vec![]), f("b.mp3", vec![("Album", String::new(), "B".into())])];
        let root = dir.join("lib");
        let roots = [root.to_str().unwrap().to_owned()];
        // A drive that isn't mounted: its root folder must not come back on the system disk.
        let missing = super::link_all(&files[..1], &roots).is_err_and(|e| e.to_string().contains("is missing")) && !root.exists();
        std::fs::create_dir_all(&root).unwrap();
        assert!(super::link_all(&files, &roots).is_err());
        let left = (files[0].to.exists(), files[1].to.exists(), src.join("a.mp3").exists(), src.join("b.mp3").exists());
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(missing);
        assert_eq!(left, (false, false, true, true));
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn search_note_names_the_tags(db: sqlx::PgPool) {
        let artist: i64 =
            sqlx::query_scalar("INSERT INTO artists (mbid, name, sort_name) VALUES (gen_random_uuid(), 'A', 'A') RETURNING id").fetch_one(&db).await.unwrap();
        let rg: i64 = sqlx::query_scalar("INSERT INTO release_groups (artist_id, mbid, title) VALUES ($1, gen_random_uuid(), 'B') RETURNING id")
            .bind(artist)
            .fetch_one(&db)
            .await
            .unwrap();
        sqlx::raw_sql(
            "INSERT INTO tags (id, label) VALUES (1, 'rock');
             INSERT INTO indexers (id, name, url) VALUES (1, 'rock', 'http://x/api');
             INSERT INTO indexer_tags VALUES (1, 1);",
        )
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(super::search_album_now(&db, rg).await.unwrap(), crate::library::NO_FIT);
        let note: Option<String> = sqlx::query_scalar("SELECT last_search_note FROM release_groups WHERE id = $1").bind(rg).fetch_one(&db).await.unwrap();
        assert_eq!(note.as_deref(), Some(crate::library::NO_FIT));
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn recent_imports_list_each_album_once(db: sqlx::PgPool) {
        sqlx::raw_sql(
            "INSERT INTO artists (id, mbid, name, sort_name) VALUES (1, gen_random_uuid(), 'A', 'A');
             INSERT INTO release_groups (id, artist_id, mbid, title) SELECT i, 1, gen_random_uuid(), 'Album ' || i FROM generate_series(1, 3) i;
             INSERT INTO downloads (id, release_group_id, title, state, imported_at) VALUES
               (1, 1, 'x', 'imported', now() - interval '3 days'), (2, 2, 'x', 'imported', now() - interval '2 days'),
               (3, 1, 'x', 'downloading', NULL), (4, 3, 'x', 'downloading', NULL);",
        )
        .execute(&db)
        .await
        .unwrap();
        let ids = |r: Vec<super::RecentImport>| r.into_iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ids(super::recent_imports(&db, 6).await.unwrap()), [2, 1]);
        super::record(&db, 4, "review", String::new()).await.unwrap();
        super::record(&db, 3, "imported", String::new()).await.unwrap();
        assert_eq!(ids(super::recent_imports(&db, 6).await.unwrap()), [1, 2]);
        assert_eq!(ids(super::recent_imports(&db, 1).await.unwrap()), [1]);
    }

    /// An album grabbed, unmonitored or removed after the list was made is left out when its turn comes.
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn search_rechecks_each_album(db: sqlx::PgPool) {
        sqlx::raw_sql(
            "INSERT INTO artists (id, mbid, name, sort_name) VALUES (1, gen_random_uuid(), 'A', 'A');
             INSERT INTO release_groups (id, artist_id, mbid, title, monitored, first_release_date)
             SELECT i, 1, gen_random_uuid(), 'Album ' || i, true, '2000' FROM generate_series(1, 4) i;",
        )
        .execute(&db)
        .await
        .unwrap();
        let ids = |todo: Vec<(i64, String, Option<usize>)>| todo.into_iter().map(|t| t.0).collect::<Vec<_>>();
        assert_eq!(ids(super::to_search(&db, None, None, false).await.unwrap()), [1, 2, 3, 4]);
        sqlx::raw_sql(
            "INSERT INTO downloads (release_group_id, title, link) VALUES (1, 'x', 'x');
             UPDATE release_groups SET monitored = false WHERE id = 2;
             DELETE FROM release_groups WHERE id = 3;",
        )
        .execute(&db)
        .await
        .unwrap();
        for id in 1..=3 {
            assert_eq!(super::search_if_wanted(&db, id, false).await.unwrap(), None, "album {id}");
        }
        assert!(super::search_if_wanted(&db, 4, false).await.unwrap().is_some());
        // Asked for by hand, an unmonitored album is searched too.
        assert!(super::search_if_wanted(&db, 2, true).await.unwrap().is_some());
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn unsure_matches_only_hold_back_auto_search(db: sqlx::PgPool) {
        sqlx::raw_sql(
            "INSERT INTO artists (id, mbid, name, sort_name) VALUES (1, gen_random_uuid(), 'A', 'A');
             INSERT INTO release_groups (id, artist_id, mbid, title, monitored, first_release_date)
             SELECT i, 1, gen_random_uuid(), 'Album ' || i, true, '2000' FROM generate_series(1, 2) i;
             INSERT INTO files (path, size, format, release_group_id, match_confidence) VALUES ('/m/1', 1, 'flac', 1, 0.8), ('/m/2', 1, 'flac', 2, 1.0);",
        )
        .execute(&db)
        .await
        .unwrap();
        assert!(super::to_search(&db, None, None, false).await.unwrap().is_empty());
        assert_eq!(super::to_search(&db, None, Some(1), true).await.unwrap(), [(1, "Album 1".to_owned(), None)]);
        assert!(super::to_search(&db, None, Some(2), true).await.unwrap().is_empty());
        let meets = "Its files already meet your quality profile";
        assert_ne!(super::search_album_now(&db, 1).await.unwrap(), meets);
        assert_eq!(super::search_album_now(&db, 2).await.unwrap(), meets);
    }

    /// After an album's files are deleted its torrent is still in qBittorrent, which refuses to add it twice.
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn sending_takes_over_a_torrent_the_client_has(db: sqlx::PgPool) {
        use axum::routing::{get, post};
        let hash = "a".repeat(40);
        let held = serde_json::json!([{ "name": "T", "progress": 1.0, "size": 1, "state": "STATE", "dlspeed": 0, "eta": 0, "tags": "mine",
                                        "content_path": "/x", "hash": hash, "infohash_v1": hash }])
        .to_string();
        let now = std::sync::Arc::new(std::sync::Mutex::new(""));
        let now2 = now.clone();
        let tagged = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let tagged2 = tagged.clone();
        let app = axum::Router::new()
            .route("/api/v2/auth/login", post(|| async { "Ok." }))
            .route("/api/v2/torrents/info", get(move || async move { held.replace("STATE", *now2.lock().unwrap()) }))
            .route("/api/v2/torrents/addTags", post(move |body: String| async move { tagged2.lock().unwrap().push(body) }))
            .route("/api/v2/torrents/add", post(|| async { "Fails." }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let rg: i64 = sqlx::query_scalar(
            "WITH a AS (INSERT INTO artists (mbid, name, sort_name) VALUES (gen_random_uuid(), 'A', 'A') RETURNING id)
             INSERT INTO release_groups (artist_id, mbid, title) SELECT id, gen_random_uuid(), 'B' FROM a RETURNING id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO download_clients (kind, name, url) VALUES ('qbittorrent', 'Q', $1)").bind(&url).execute(&db).await.unwrap();
        let link = format!("magnet:?xt=urn:btih:{hash}");
        let state = async || sqlx::query_scalar::<_, String>("SELECT state FROM downloads").fetch_all(&db).await.unwrap();
        // One that can't finish by itself is left alone, and the user told why.
        for (s, why) in [("missingFiles", "missing"), ("error", "error"), ("pausedDL", "stopped"), ("stoppedDL", "stopped")] {
            *now.lock().unwrap() = s;
            let e = crate::library::send(&db, rg, "T", &link).await.expect_err(s).to_string();
            assert!(e.contains(why), "{s}: {e}");
            assert!(state().await.is_empty() && tagged.lock().unwrap().is_empty(), "{s}");
        }
        for s in ["downloading", "queuedDL", "stalledDL", "checkingDL", "metaDL", "pausedUP", "stoppedUP", "stalledUP"] {
            *now.lock().unwrap() = s;
            sqlx::query("DELETE FROM downloads").execute(&db).await.unwrap();
            crate::library::send(&db, rg, "T", &link).await.expect(s);
            assert_eq!(std::mem::take(&mut *tagged.lock().unwrap()), [format!("hashes={hash}&tags=zuppa")], "{s}");
        }
        assert_eq!(state().await, ["downloading"]);
        // Now it belongs to that download, so another one can't take it.
        assert!(crate::library::send(&db, rg, "T", &link).await.is_err());
        assert_eq!(state().await, ["downloading"]);
    }

    /// A torrent ignored for any album is not sent again when another indexer lists it under another link (#74).
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn search_skips_known_bad_hashes(db: sqlx::PgPool) {
        use axum::routing::{get, post};
        let (bad, good) = ("a".repeat(40), "b".repeat(40));
        // The bad one has more seeders, so it is tried first.
        let item = |hash: &str, seeders: i32| {
            format!(
                r#"<item><title>Artist Album FLAC</title><link>magnet:?xt=urn:btih:{hash}&amp;tr=new</link><size>300000000</size><attr name="seeders" value="{seeders}"/></item>"#
            )
        };
        let feed = format!("<rss><channel>{}{}</channel></rss>", item(&bad, 9), item(&good, 1));
        let app = axum::Router::new()
            .route("/api", get(move || async move { feed }))
            .route("/api/v2/auth/login", post(|| async { "Ok." }))
            .route("/api/v2/torrents/info", get(|| async { "[]" }))
            .route("/api/v2/torrents/add", post(|| async { "Ok." }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let rgs: Vec<i64> = sqlx::query_scalar(
            "WITH a AS (INSERT INTO artists (mbid, name, sort_name) VALUES (gen_random_uuid(), 'Artist', 'Artist') RETURNING id)
             INSERT INTO release_groups (artist_id, mbid, title) SELECT id, gen_random_uuid(), t FROM a, unnest(ARRAY['Album', 'Other']) t RETURNING id",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO indexers (name, url) VALUES ('I', $1)").bind(format!("{url}/api")).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO download_clients (kind, name, url) VALUES ('qbittorrent', 'Q', $1)").bind(&url).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO downloads (release_group_id, title, state, message, link, hash) VALUES ($1, 'T', 'failed', 'Ignored', 'old link', $2)")
            .bind(rgs[1])
            .bind(&bad)
            .execute(&db)
            .await
            .unwrap();
        let note = super::search_album_now(&db, rgs[0]).await.unwrap();
        let sent: Vec<String> = sqlx::query_scalar("SELECT hash FROM downloads WHERE release_group_id = $1").bind(rgs[0]).fetch_all(&db).await.unwrap();
        assert_eq!(sent, [good], "{note}");
    }

    /// Staging clears what a cut-off import left, and importing a staged upgrade again changes nothing.
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn finish_stages_once(db: sqlx::PgPool) {
        let dir = std::env::temp_dir().join(format!("zuppa-stage-{}", std::process::id()));
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let song = src.join("01 - Song.mp3");
        std::fs::write(&song, b"music").unwrap();
        std::fs::create_dir(dir.join("lib")).unwrap();
        crate::library::set_library_path(&db, dir.join("lib").to_str().unwrap()).await.unwrap();
        let artist: i64 =
            sqlx::query_scalar("INSERT INTO artists (mbid, name, sort_name) VALUES (gen_random_uuid(), 'A', 'A') RETURNING id").fetch_one(&db).await.unwrap();
        let rg: i64 = sqlx::query_scalar(
            "INSERT INTO release_groups (artist_id, mbid, title, first_release_date) VALUES ($1, gen_random_uuid(), 'B', '2000') RETURNING id",
        )
        .bind(artist)
        .fetch_one(&db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO files (path, size, format, release_group_id) VALUES ('/old.mp3', 1, 'mp3', $1)").bind(rg).execute(&db).await.unwrap();
        let id: i64 = sqlx::query_scalar("INSERT INTO downloads (release_group_id, title, state) VALUES ($1, 'T', 'review') RETURNING id")
            .bind(rg)
            .fetch_one(&db)
            .await
            .unwrap();
        let path = src.to_str().unwrap();

        // As after a crash: the song is already staged, as a hardlink to the download.
        let mut plan = super::plan_import(&db, id, path, false).await.unwrap();
        assert!(plan.upgrade);
        // No tag fixes, as those would give the staged song a file of its own.
        plan.files[0].tags.clear();
        super::link_all(&plan.files, &crate::library::root_paths(&db).await.unwrap()).unwrap();
        let staged = plan.files[0].to.clone();
        assert!(super::place(&db, id, plan).await.unwrap().1);
        assert_eq!((std::fs::read(&song).unwrap(), std::fs::read(&staged).unwrap()), (b"music".to_vec(), b"music".to_vec()));

        sqlx::query("UPDATE downloads SET state = 'upgrade', message = 'first' WHERE id = $1").bind(id).execute(&db).await.unwrap();
        super::finish(&db, id, path, true, &[]).await.unwrap();
        let row: (String, String) = sqlx::query_as("SELECT state, message FROM downloads WHERE id = $1").bind(id).fetch_one(&db).await.unwrap();
        let left = (std::fs::read(&song).unwrap(), std::fs::read(&staged).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(row, ("upgrade".to_owned(), "first".to_owned()));
        assert_eq!(left, (b"music".to_vec(), b"music".to_vec()));
    }

    /// Only the empty mount point of the library's drive is left: the download waits instead of failing.
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn import_waits_for_an_unmounted_drive(db: sqlx::PgPool) {
        let dir = std::env::temp_dir().join(format!("zuppa-unmounted-{}", std::process::id()));
        let (src, lib) = (dir.join("src"), dir.join("lib"));
        for d in [&src, &lib] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(src.join("01 - Song.mp3"), b"music").unwrap();
        crate::library::set_library_path(&db, lib.to_str().unwrap()).await.unwrap();
        sqlx::query("INSERT INTO files (path, size, format) VALUES ($1, 1, 'mp3')").bind(lib.join("x.mp3").to_str()).execute(&db).await.unwrap();
        let id: i64 = sqlx::query_scalar(
            "WITH a AS (INSERT INTO artists (mbid, name, sort_name) VALUES (gen_random_uuid(), 'A', 'A') RETURNING id),
                  r AS (INSERT INTO release_groups (artist_id, mbid, title, first_release_date) SELECT id, gen_random_uuid(), 'B', '2000' FROM a RETURNING id)
             INSERT INTO downloads (release_group_id, title, state) SELECT id, 'T', 'downloading' FROM r RETURNING id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let import = async || -> (String, String) {
            super::finish(&db, id, src.to_str().unwrap(), true, &[]).await.unwrap();
            sqlx::query_as("SELECT state, message FROM downloads WHERE id = $1").bind(id).fetch_one(&db).await.unwrap()
        };
        let waiting = import().await;
        let untouched = std::fs::read_dir(&lib).unwrap().next().is_none();
        // Mounted again: it is tried for real, and fails as this isn't real music.
        std::fs::write(lib.join("x.mp3"), b"music").unwrap();
        let tried = import().await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(waiting.0 == "downloading" && waiting.1.starts_with("Import is waiting"), "{waiting:?}");
        assert!(untouched);
        assert_eq!(tried.0, "failed", "{tried:?}");
    }

    /// Imports go to the artist's root folder, and a staged upgrade is found again after that one changed.
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn imports_into_the_artists_root_folder(db: sqlx::PgPool) {
        let dir = std::env::temp_dir().join(format!("zuppa-import-root-{}", std::process::id()));
        let (src, one, two) = (dir.join("src"), dir.join("one"), dir.join("two"));
        for d in [&src, &one, &two] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(src.join("01 - Song.mp3"), b"music").unwrap();
        crate::library::set_library_path(&db, one.to_str().unwrap()).await.unwrap();
        sqlx::query("INSERT INTO root_folders (id, name, path) VALUES (2, 'Two', $1)").bind(two.to_str().unwrap()).execute(&db).await.unwrap();
        let rg: i64 = sqlx::query_scalar(
            "WITH a AS (INSERT INTO artists (mbid, name, sort_name, root_folder_id) VALUES (gen_random_uuid(), 'A', 'A', 2) RETURNING id)
             INSERT INTO release_groups (artist_id, mbid, title, first_release_date) SELECT id, gen_random_uuid(), 'B', '2000' FROM a RETURNING id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let mut results = Vec::new();
        for upgrade in [false, true, true] {
            sqlx::query("UPDATE artists SET root_folder_id = 2").execute(&db).await.unwrap();
            let id: i64 = sqlx::query_scalar("INSERT INTO downloads (release_group_id, title, state) VALUES ($1, 'T', 'review') RETURNING id")
                .bind(rg)
                .fetch_one(&db)
                .await
                .unwrap();
            let mut plan = super::plan_import(&db, id, src.to_str().unwrap(), false).await.unwrap();
            // Not real music, so it can't be tagged.
            plan.files[0].tags.clear();
            let (to, target) = (plan.files[0].to.clone(), plan.files[0].target.clone());
            assert_eq!(super::place(&db, id, plan).await.unwrap().1, upgrade);
            results.push(to.starts_with(&two) && target.starts_with(&two) && to.exists());
            if upgrade {
                sqlx::query("UPDATE downloads SET state = 'upgrade' WHERE id = $1").bind(id).execute(&db).await.unwrap();
                sqlx::query("UPDATE artists SET root_folder_id = 1").execute(&db).await.unwrap();
                // First Discard, then Replace.
                if results.len() == 2 {
                    super::discard_files(&db, id).await.unwrap();
                } else {
                    super::replace_files(&db, id).await.unwrap();
                }
                results.push(!to.parent().unwrap().exists() && target.exists());
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(results, [true; 5]);
    }

    /// Remove and Retry delete a waiting upgrade's staged copy, but nobody else's, and not if the client fails (#81).
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn remove_and_retry_delete_staged_files(db: sqlx::PgPool) {
        let root = std::env::temp_dir().join(format!("zuppa-forget-{}", std::process::id()));
        crate::library::set_library_path(&db, root.to_str().unwrap()).await.unwrap();
        let rg: i64 = sqlx::query_scalar(
            "WITH a AS (INSERT INTO artists (mbid, name, sort_name) VALUES (gen_random_uuid(), 'A', 'A') RETURNING id)
             INSERT INTO release_groups (artist_id, mbid, title) SELECT id, gen_random_uuid(), 'B' FROM a RETURNING id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let mut ups = Vec::new();
        for _ in 0..5 {
            let id: i64 = sqlx::query_scalar("INSERT INTO downloads (release_group_id, title, state) VALUES ($1, 'T', 'upgrade') RETURNING id")
                .bind(rg)
                .fetch_one(&db)
                .await
                .unwrap();
            let stage = super::staging_dir(&db, id).await.unwrap();
            std::fs::create_dir_all(&stage).unwrap();
            let song = stage.join("1.mp3");
            std::fs::write(&song, b"music").unwrap();
            sqlx::query("UPDATE downloads SET staged = ARRAY[$2] WHERE id = $1").bind(id).bind(song.to_str().unwrap()).execute(&db).await.unwrap();
            ups.push((id, stage));
        }
        super::forget(&db, ups[0].0, "upgrade", false, false, false).await.unwrap();
        super::forget(&db, ups[1].0, "upgrade", false, true, false).await.unwrap();
        super::retry_search(&db, ups[2].0, "upgrade", false).await.unwrap();
        // Nothing listens there.
        sqlx::query(
            "WITH c AS (INSERT INTO download_clients (kind, name, url) VALUES ('qbittorrent', 'Q', 'http://127.0.0.1:1') RETURNING id)
             UPDATE downloads SET client_id = (SELECT id FROM c) WHERE id = $1",
        )
        .bind(ups[3].0)
        .execute(&db)
        .await
        .unwrap();
        let refused = super::forget(&db, ups[3].0, "upgrade", false, false, false).await.is_err();
        let left: Vec<bool> = ups.iter().map(|(_, d)| d.exists()).collect();
        std::fs::remove_dir_all(&root).unwrap();
        assert!(refused);
        assert_eq!(left, [false, false, false, true, true]);
        let rows: Vec<(i64, String, i32)> = sqlx::query_as("SELECT id, state, cardinality(staged) FROM downloads ORDER BY id").fetch_all(&db).await.unwrap();
        let row = |i: usize, state: &str, staged| (ups[i].0, state.to_owned(), staged);
        assert_eq!(rows, [row(1, "failed", 0), row(2, "failed", 0), row(3, "upgrade", 1), row(4, "upgrade", 1)]);
    }

    /// An import holds the lock while its row still says `downloading`; a removal or retry waiting for it must not undo its result.
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn remove_and_retry_spare_a_finished_import(db: sqlx::PgPool) {
        use super::*;
        let root = std::env::temp_dir().join(format!("zuppa-race-{}", std::process::id()));
        crate::library::set_library_path(&db, root.to_str().unwrap()).await.unwrap();
        let rg: i64 = sqlx::query_scalar(
            "WITH a AS (INSERT INTO artists (mbid, name, sort_name) VALUES (gen_random_uuid(), 'A', 'A') RETURNING id)
             INSERT INTO release_groups (artist_id, mbid, title) SELECT id, gen_random_uuid(), 'B' FROM a RETURNING id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let mut wrong = Vec::new();
        for retried in [false, true] {
            // (state when asked, state after the wait, whether the row is left alone)
            for (before, after, kept) in [
                ("downloading", "imported", true),
                ("downloading", "upgrade", true),
                ("review", "imported", true),
                ("downloading", "review", false),
                ("imported", "imported", false),
                ("downloading", "gone", false),
            ] {
                let id: i64 = sqlx::query_scalar("INSERT INTO downloads (release_group_id, title, state) VALUES ($1, 'T', $2) RETURNING id")
                    .bind(rg)
                    .bind(before)
                    .fetch_one(&db)
                    .await
                    .unwrap();
                let import = IMPORTING.lock().await;
                let (user, state) = (User { username: "u".into() }, State(AppState { db: db.clone() }));
                let form = axum::Form(RemoveForm { delete_files: false, ignore: false, keep: false });
                let asked =
                    tokio::spawn(async move { if retried { retry(user, state, Path(id), form).await } else { remove(user, state, Path(id), form).await } });
                tokio::time::sleep(Duration::from_millis(300)).await;
                let song = staging_dir(&db, id).await.unwrap().join("1.mp3");
                if after == "gone" {
                    sqlx::query("DELETE FROM downloads WHERE id = $1").bind(id).execute(&db).await.unwrap();
                } else {
                    if after == "upgrade" {
                        std::fs::create_dir_all(song.parent().unwrap()).unwrap();
                        std::fs::write(&song, b"music").unwrap();
                        sqlx::query("UPDATE downloads SET staged = ARRAY[$2] WHERE id = $1").bind(id).bind(song.to_str().unwrap()).execute(&db).await.unwrap();
                    }
                    record(&db, id, after, "done".into()).await.unwrap();
                }
                drop(import);
                let answer = asked.await.unwrap().into_response();
                let status = answer.status().as_u16();
                let page = axum::body::to_bytes(answer.into_body(), usize::MAX).await.unwrap();
                let page = String::from_utf8_lossy(&page);
                assert_eq!(page.contains("finished importing in the meantime"), kept, "{before} -> {after}");
                assert!(!page.contains("Open the review queue"));
                let row: Option<(String, String)> =
                    sqlx::query_as("SELECT state, message FROM downloads WHERE id = $1").bind(id).fetch_optional(&db).await.unwrap();
                let row = row.as_ref().map(|(s, m)| (s.as_str(), m.as_str()));
                let expected = match (kept, retried) {
                    (true, _) => (200, Some((after, "done"))),
                    (false, true) if after == "gone" => (200, None),
                    (false, true) => (303, Some(("failed", "Retried with a new search"))),
                    (false, false) => (303, None),
                };
                if (status, row) != expected || song.exists() != (after == "upgrade") {
                    wrong.push(format!("retry {retried}, {before} -> {after}: {status} {row:?}, staged file {}", song.exists()));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&root);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Replace leaves unsure matches alone, and fails without touching anything when one is in the way (#79).
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn replace_keeps_unsure_matches(db: sqlx::PgPool) {
        use super::{AppState, Path, State};
        let root = std::env::temp_dir().join(format!("zuppa-replace-unsure-{}", std::process::id()));
        crate::library::set_library_path(&db, root.to_str().unwrap()).await.unwrap();
        let rg: i64 = sqlx::query_scalar(
            "WITH a AS (INSERT INTO artists (mbid, name, sort_name) VALUES (gen_random_uuid(), 'A', 'A') RETURNING id)
             INSERT INTO release_groups (artist_id, mbid, title) SELECT id, gen_random_uuid(), 'B' FROM a RETURNING id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let id: i64 = sqlx::query_scalar("INSERT INTO downloads (release_group_id, title, state) VALUES ($1, 'T', 'upgrade') RETURNING id")
            .bind(rg)
            .fetch_one(&db)
            .await
            .unwrap();
        let stage = super::staging_dir(&db, id).await.unwrap();
        std::fs::create_dir_all(&stage).unwrap();
        let (staged, sure, guess) = (stage.join("new.mp3"), root.join("sure.mp3"), root.join("guess.mp3"));
        std::fs::write(&staged, b"new").unwrap();
        for (path, confidence) in [(&sure, 1.0f32), (&guess, 0.5)] {
            std::fs::write(path, b"old").unwrap();
            sqlx::query("INSERT INTO files (path, size, format, release_group_id, match_confidence) VALUES ($1, 1, 'mp3', $2, $3)")
                .bind(path.to_str().unwrap())
                .bind(rg)
                .bind(confidence)
                .execute(&db)
                .await
                .unwrap();
        }
        let aim = async |target: &std::path::Path| {
            sqlx::query("UPDATE downloads SET staged = ARRAY[$2], targets = ARRAY[$3] WHERE id = $1")
                .bind(id)
                .bind(staged.to_str().unwrap())
                .bind(target.to_str().unwrap())
                .execute(&db)
                .await
                .unwrap();
        };
        let read = |p: &std::path::Path| std::fs::read(p).ok();
        let click = async || {
            let user = crate::auth::User { username: "u".into() };
            let Ok(res) = super::replace(user, State(AppState { db: db.clone() }), Path(id)).await else { return "500".to_owned() };
            String::from_utf8(axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap()
        };
        aim(&guess).await;
        let unsure = click().await;
        let untouched = (read(&staged), read(&sure), read(&guess));
        let state: String = sqlx::query_scalar("SELECT state FROM downloads WHERE id = $1").bind(id).fetch_one(&db).await.unwrap();
        // A file no scan has seen can't be reviewed.
        let stray = root.join("stray.mp3");
        std::fs::write(&stray, b"old").unwrap();
        aim(&stray).await;
        let unknown = click().await;
        aim(&sure).await;
        super::replace_files(&db, id).await.unwrap();
        let replaced = (read(&sure), read(&guess));
        std::fs::remove_dir_all(&root).unwrap();
        assert!(unsure.contains(&format!("which album this is: {}. Review it", guess.display())), "{unsure}");
        assert!(unknown.contains(&format!("not a confirmed file of this album: {}. Move", stray.display())), "{unknown}");
        assert_eq!(state, "upgrade");
        assert_eq!(untouched, (Some(b"new".to_vec()), Some(b"old".to_vec()), Some(b"old".to_vec())));
        assert_eq!(replaced, (Some(b"new".to_vec()), Some(b"old".to_vec())));
        let rows: Vec<(String, f32)> =
            sqlx::query_as("SELECT path, match_confidence FROM files WHERE release_group_id = $1 ORDER BY path").bind(rg).fetch_all(&db).await.unwrap();
        assert_eq!(rows, [(guess.to_str().unwrap().to_owned(), 0.5), (sure.to_str().unwrap().to_owned(), 1.0)]);
    }

    /// A Replace that fails, on a move or on saving, puts everything back, and works once the cause is gone (#72).
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn failed_replace_keeps_the_album(db: sqlx::PgPool) {
        let root = std::env::temp_dir().join(format!("zuppa-replace-{}", std::process::id()));
        crate::library::set_library_path(&db, root.to_str().unwrap()).await.unwrap();
        let artist: i64 =
            sqlx::query_scalar("INSERT INTO artists (mbid, name, sort_name) VALUES (gen_random_uuid(), 'A', 'A') RETURNING id").fetch_one(&db).await.unwrap();
        let rg: i64 = sqlx::query_scalar("INSERT INTO release_groups (artist_id, mbid, title) VALUES ($1, gen_random_uuid(), 'B') RETURNING id")
            .bind(artist)
            .fetch_one(&db)
            .await
            .unwrap();
        let id: i64 = sqlx::query_scalar("INSERT INTO downloads (release_group_id, title, state) VALUES ($1, 'T', 'upgrade') RETURNING id")
            .bind(rg)
            .fetch_one(&db)
            .await
            .unwrap();
        let stage = super::staging_dir(&db, id).await.unwrap();
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::create_dir_all(root.join("B")).unwrap();
        let paths = |dir: &std::path::Path, names: [&str; 2]| names.map(|n| dir.join(n).to_str().unwrap().to_owned());
        let old = paths(&root.join("B"), ["1.mp3", "2.mp3"]);
        let staged = paths(&stage, ["1.mp3", "2.flac"]);
        // The first takes an old file's place; the second needs a folder where a file is in the way.
        let targets = paths(&root.join("B"), ["1.mp3", "CD 02/2.flac"]);
        let blocker = root.join("B/CD 02");
        std::fs::write(&blocker, b"in the way").unwrap();
        for p in &old {
            std::fs::write(p, format!("old {p}")).unwrap();
            sqlx::query("INSERT INTO files (path, size, format, release_group_id, match_confidence) VALUES ($1, 1, 'mp3', $2, 1.0)")
                .bind(p)
                .bind(rg)
                .execute(&db)
                .await
                .unwrap();
        }
        for p in &staged {
            std::fs::write(p, format!("new {p}")).unwrap();
        }
        sqlx::query("UPDATE downloads SET staged = $2, targets = $3 WHERE id = $1").bind(id).bind(&staged[..]).bind(&targets[..]).execute(&db).await.unwrap();
        let untouched = || {
            old.iter().all(|p| std::fs::read_to_string(p).is_ok_and(|s| s == format!("old {p}")))
                && staged.iter().all(|p| std::fs::read_to_string(p).is_ok_and(|s| s == format!("new {p}")))
        };

        assert!(super::replace_files(&db, id).await.is_err());
        assert!(untouched(), "a failed move must put the files back");

        std::fs::remove_file(&blocker).unwrap();
        // Fails only at commit, when the files have already moved.
        for sql in [
            "CREATE FUNCTION no() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'no'; END $$",
            "CREATE CONSTRAINT TRIGGER no AFTER UPDATE ON downloads DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION no()",
        ] {
            sqlx::query(sql).execute(&db).await.unwrap();
        }
        assert!(super::replace_files(&db, id).await.is_err());
        assert!(untouched(), "a failed save must put the files back");

        sqlx::query("DROP TRIGGER no ON downloads").execute(&db).await.unwrap();
        super::replace_files(&db, id).await.unwrap();
        for (from, to) in staged.iter().zip(&targets) {
            assert_eq!(std::fs::read_to_string(to).unwrap(), format!("new {from}"));
        }
        let mut left: Vec<_> = std::fs::read_dir(root.join("B")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, ["1.mp3", "CD 02"]);
        assert!(!stage.exists());
        let state: String = sqlx::query_scalar("SELECT state FROM downloads WHERE id = $1 AND imported_at IS NOT NULL").bind(id).fetch_one(&db).await.unwrap();
        let rows: Vec<String> = sqlx::query_scalar("SELECT path FROM files ORDER BY path").fetch_all(&db).await.unwrap();
        assert_eq!((state.as_str(), rows), ("imported", targets.to_vec()));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A target that is already a hardlink to the download must not be copied over: that would empty both.
    #[test]
    fn link_all_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("zuppa-overwrite-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (from, to) = (dir.join("torrent.mp3"), dir.join("song.mp3"));
        std::fs::write(&from, b"music").unwrap();
        std::fs::hard_link(&from, &to).unwrap();
        let f = super::Planned { from: from.to_string_lossy().into_owned(), to: to.clone(), target: to.clone(), tags: vec![], off: false, renamed: None };
        let failed = super::link_all(&[f], &[dir.to_str().unwrap().to_owned()]).is_err();
        let left = (std::fs::read(&from).unwrap(), std::fs::read(&to).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(failed);
        assert_eq!(left, (b"music".to_vec(), b"music".to_vec()));
    }

    /// A copy that fails halfway takes its partial file with it, but never a file that was there before.
    #[test]
    fn link_all_removes_a_partial_copy() {
        let dir = std::env::temp_dir().join(format!("zuppa-partial-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let link = |from: &str, to: &std::path::Path| {
            let f = super::Planned { from: from.into(), to: to.into(), target: to.into(), tags: vec![], off: false, renamed: None };
            super::link_all(&[f], &[dir.to_str().unwrap().to_owned()]).is_err()
        };
        // On another filesystem, and opens fine but can't be read from the start: the copy fails after creating its target.
        let (partial, kept) = (dir.join("partial.mp3"), dir.join("kept.mp3"));
        std::fs::write(&kept, b"music").unwrap();
        let failed = (link("/proc/self/mem", &partial), link(dir.join("gone.mp3").to_str().unwrap(), &kept));
        let left = (partial.exists(), std::fs::read(&kept).ok());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(failed, (true, true));
        assert_eq!(left, (false, Some(b"music".to_vec())));
    }

    #[test]
    fn nothing_usable_reasons() {
        use super::nothing_usable;
        assert_eq!(nothing_usable(0, None, false, 0), "No results found");
        assert_eq!(nothing_usable(0, None, false, 2), "No results found (2 sources couldn't be reached)");
        assert_eq!(nothing_usable(1, Some(("A B 128", "No seeders")), false, 0), "1 result, none usable. Closest: “A B 128”: No seeders");
        assert_eq!(nothing_usable(4, Some(("x", "y")), true, 0), "4 results, none better than your current files");
        assert_eq!(nothing_usable(2, None, false, 1), "2 results, all already tried and failed (1 source couldn't be reached)");
    }

    #[test]
    fn humanizes() {
        assert_eq!(super::human_bytes(512), "512.0 B");
        assert_eq!(super::human_bytes(1536 * 1024), "1.5 MB");
        assert_eq!(super::human_eta(3900), "1h 05m");
        assert_eq!(super::human_eta(8_640_000), "∞");
    }

    #[test]
    fn belongs_by_album_tag_or_mbid() {
        let mbid = "6e8d1b8e-0000-0000-0000-000000000000";
        let tag = |album: Option<&str>, rg: Option<&str>| Tags { album: album.map(Into::into), mb_release_group_id: rg.map(Into::into), ..Default::default() };
        assert!(super::belongs(&tag(Some("Ágætis byrjun!"), None), "Agætis Byrjun", mbid));
        assert!(super::belongs(&tag(Some("Other"), Some(&mbid.to_uppercase())), "Album", mbid));
        assert!(!super::belongs(&tag(Some("Album (Live)"), None), "Album", mbid));
        assert!(!super::belongs(&tag(None, None), "Album", mbid));
        assert!(super::belongs(&tag(Some("÷"), None), "÷", mbid));
        assert!(!super::belongs(&tag(Some("+"), None), "÷", mbid));
    }

    #[test]
    fn plans_targets_tags_and_off_files() {
        use std::path::Path;
        let t = |album: &str, track| Tags {
            album: Some(album.into()),
            album_artist: Some("A".into()),
            title: Some(format!("T{track}")),
            track: Some(track),
            ..Default::default()
        };
        let files = || vec![("/dl/1.flac".to_owned(), "flac".to_owned(), t("Album", 1)), ("/dl/2.flac".into(), "flac".into(), t("Other", 2))];
        let root = Path::new("/nonexistent-zuppa-lib");
        let plan = super::plan_files(files(), root, Path::new("/stage"), "{artist}/{album}/{track} {title}", "A", "Album", "x", "2001", false, &[]).unwrap();
        assert_eq!(plan[0].target, root.join("A/Album/01 T1.flac"));
        assert_eq!(plan[0].to, plan[0].target);
        assert!(plan[0].tags.is_empty() && !plan[0].off);
        assert_eq!(plan[1].tags, vec![("Album", "Other".to_owned(), "Album".to_owned())]);
        assert!(plan[1].off);
        // The id of a previewed plan follows any change in where files go.
        let id = |files| super::plan_id(&super::Plan { rg: 1, album: String::new(), upgrade: false, stage: "/stage".into(), files });
        let again = super::plan_files(files(), root, Path::new("/stage"), "{artist}/{album}/{track} {title}", "A", "Album", "x", "2001", false, &[]).unwrap();
        let moved = super::plan_files(files(), root, Path::new("/stage"), "{album}/{track} {title}", "A", "Album", "x", "2001", false, &[]).unwrap();
        let (plan_id, again, moved) = (id(plan), id(again), id(moved));
        assert!(plan_id == again && plan_id != moved);
        let up = super::plan_files(files(), root, Path::new("/stage"), "{artist}/{album}/{track} {title}", "A", "Album", "x", "2001", true, &[]).unwrap();
        assert_eq!(up[1].to, Path::new("/stage/001-02 T2.flac"));
        // Same title, no track number: the track comes from the file name, then clashes are named after the file, then numbered.
        let notrack = |p: &str| (p.to_owned(), "mp3".to_owned(), Tags { album: Some("Album".into()), title: Some("Same".into()), ..Default::default() });
        let same = vec![notrack("/dl/03 - a.mp3"), notrack("/dl/03 - b.mp3"), notrack("/x/03 - b.mp3"), notrack("/dl/04 c.mp3")];
        let plan = super::plan_files(same, root, Path::new("/stage"), "{artist}/{album}/{track} {title}", "A", "Album", "x", "2001", false, &[]).unwrap();
        let names: Vec<_> = plan.iter().map(|f| f.target.strip_prefix(root).unwrap().to_str().unwrap().to_owned()).collect();
        assert_eq!(names, ["A/Album/03 a.mp3", "A/Album/03 b.mp3", "A/Album/03 b (2).mp3", "A/Album/04 Same.mp3"]);
        assert!(plan[3].renamed.is_none() && plan.iter().take(3).all(|f| f.renamed.is_some()));
        assert_eq!(super::leading_number("12. x"), Some(12));
        assert_eq!(super::leading_number("2003 live"), None);
        let mut plan = super::Plan { rg: 1, album: "Album".into(), upgrade: false, stage: "/stage".into(), files: plan };
        super::apply_choices(&mut plan, &[("skip:/dl/03 - a.mp3".to_owned(), "on".to_owned())]).unwrap();
        assert_eq!(plan.files.len(), 3);
    }

    #[test]
    fn finds_downloads_left_behind() {
        let now = chrono::Utc::now();
        let left = |state: &str, needs_check, minutes| {
            super::DownloadRow {
                id: 1,
                album_id: 1,
                album: String::new(),
                artist_id: 1,
                artist: String::new(),
                title: String::new(),
                state: state.into(),
                message: String::new(),
                added_at: now - chrono::TimeDelta::minutes(minutes),
                hash: String::new(),
                client: None,
                needs_check,
            }
            .left_behind(now)
        };
        assert!(left("review", true, 0) && left("failed", true, 0) && left("downloading", false, 60));
        assert!(!left("downloading", false, 1), "just sent, not on the client yet");
        assert!(!left("failed", false, 60) && !left("imported", false, 60) && !left("upgrade", false, 60));
    }

    #[test]
    fn filters_downloads() {
        use super::{DownloadRow, Filter, Torrent};
        let t = |name: &str, state: &str, size: i64, progress: f64| Torrent {
            name: name.into(),
            progress,
            size,
            state: state.into(),
            dlspeed: 0,
            eta: 0,
            tags: String::new(),
            content_path: String::new(),
            hash: String::new(),
            infohash_v1: String::new(),
            infohash_v2: String::new(),
            download_id: None,
            client: "qBittorrent".into(),
        };
        let d = |state: &str| DownloadRow {
            title: String::new(),
            added_at: chrono::DateTime::UNIX_EPOCH,
            id: 1,
            album_id: 1,
            album: "The Wall".into(),
            artist_id: 1,
            artist: "Pink Floyd".into(),
            state: state.into(),
            message: String::new(),
            hash: String::new(),
            client: None,
            needs_check: false,
        };
        let a = t("PF - The Wall [FLAC]", "downloading", 600 << 20, 0.5);
        let b = t("Other", "error", 2 << 30, 0.1);
        let m = |q: &str, t: &Torrent, d: Option<&DownloadRow>| Filter::parse(q).matches(t, d);
        assert!(m("", &a, None));
        assert!(m("floyd", &a, Some(&d("pending"))) && !m("floyd", &a, None));
        assert!(m("artist:\"pink floyd\" album:wall", &a, Some(&d("pending"))));
        assert!(m("status:downloading status:error", &b, None) && !m("status:seeding", &b, None));
        assert!(m("status:active -status:error", &a, None) && !m("-status:error", &b, None));
        assert!(m("status:attention", &a, Some(&d("review"))) && m("status:attention", &b, None) && !m("status:attention", &a, None));
        assert!(m("import:waiting", &a, Some(&d("pending"))) && m("import:none", &a, None) && !m("-import:imported", &a, Some(&d("imported"))));
        assert!(m("size:>500mb size:<1gb", &a, None) && !m("size:>1gb", &a, None) && m("size:2gb", &b, None));
        assert!(m("progress:<50", &b, None) && m("progress:50", &a, None) && !m("progress:>=60", &a, None));
        assert!(!m("size:>lots", &a, None), "bad numbers match nothing");
        assert!(m("bogus:wall", &t("bogus:wall", "", 0, 0.0), None), "unknown keys are plain words");
        assert!(m("client:qbit", &a, None));

        use super::news;
        let done = t("Done", "stalledUP", 1, 1.0);
        assert_eq!((news(Some(&a), Some(&d("downloading"))), news(Some(&b), None)), ("", "download error"));
        assert_eq!((news(Some(&done), Some(&d("downloading"))), news(Some(&done), Some(&d("imported")))), ("download finished", "imported"));
        assert_eq!((news(Some(&done), Some(&d("review"))), news(None, Some(&d("downloading")))), ("check the import", "no longer in the download client"));
        let failed = DownloadRow { needs_check: true, ..d("failed") };
        assert_eq!((news(None, Some(&failed)), news(Some(&done), Some(&d("failed")))), ("failed", ""), "ignored or retried ones are no news");
    }
}
