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
    library::{self, PathFields},
    render,
    sources::{ClientRow, qbittorrent::Torrent, torznab::words},
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/downloads", get(page))
        .route("/downloads/list", get(list))
        .route("/downloads/{id}/import", post(import_anyway))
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
}

async fn page(user: User, State(s): State<AppState>) -> Result<Response, AppError> {
    let upgrades = sqlx::query_as(
        "SELECT d.id, r.title AS album, d.title, d.targets,
                ARRAY(SELECT f.path FROM files f WHERE f.release_group_id = r.id ORDER BY f.path) AS old
         FROM downloads d JOIN release_groups r ON r.id = d.release_group_id WHERE d.state = 'upgrade' ORDER BY d.id",
    )
    .fetch_all(&s.db)
    .await?;
    render(DownloadsPage { user: Some(user), upgrades })
}

/// Confirmed upgrade: deletes the album's current files and moves the staged ones into place.
/// Nothing is deleted unless every staged file is there and no target belongs to another album.
async fn replace(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let (rg, staged, targets): (i64, Vec<String>, Vec<String>) =
        sqlx::query_as("SELECT release_group_id, staged, targets FROM downloads WHERE id = $1 AND state = 'upgrade'")
            .bind(id)
            .fetch_one(&s.db)
            .await?;
    let old: Vec<String> = sqlx::query_scalar("SELECT path FROM files WHERE release_group_id = $1").bind(rg).fetch_all(&s.db).await?;
    let stage_dir = staging_dir(&s.db, id).await?;
    let (old2, targets2) = (old.clone(), targets.clone());
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        for (from, to) in staged.iter().zip(&targets2) {
            anyhow::ensure!(std::path::Path::new(from).exists(), "the staged file {from} is gone; discard this upgrade");
            anyhow::ensure!(!std::path::Path::new(to).exists() || old2.contains(to), "{to} exists and is not part of this album");
        }
        for p in &old2 {
            match std::fs::remove_file(p) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e).with_context(|| format!("deleting {p}")),
                _ => {}
            }
        }
        for (from, to) in staged.iter().zip(&targets2) {
            let dir = std::path::Path::new(to).parent().context("no parent folder")?;
            std::fs::create_dir_all(dir).with_context(|| format!("creating folder {}", dir.display()))?;
            std::fs::rename(from, to).with_context(|| format!("moving {from} to {to}"))?;
        }
        // Best effort: what's left is an empty folder.
        let _ = std::fs::remove_dir_all(stage_dir);
        Ok(())
    })
    .await??;
    let mut tx = s.db.begin().await?;
    sqlx::query("DELETE FROM files WHERE path = ANY($1)").bind(&old).execute(&mut *tx).await?;
    pin(&mut *tx, &targets, rg).await?;
    sqlx::query("UPDATE downloads SET state = 'imported', message = $2, staged = '{}' WHERE id = $1")
        .bind(id)
        .bind(format!("Upgrade replaced {} files with {}", old.len(), targets.len()))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    crate::jobs::enqueue_once(&s.db, "library_scan", serde_json::Value::Null).await?;
    crate::notify::library_changed(&s.db);
    Ok(Redirect::to("/downloads").into_response())
}

/// Rejected upgrade: deletes the staged copy only and keeps the release as failed so it isn't grabbed again.
async fn discard(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let dir = staging_dir(&s.db, id).await?;
    tokio::task::spawn_blocking(move || match std::fs::remove_dir_all(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).with_context(|| format!("deleting {}", dir.display())),
        _ => Ok(()),
    })
    .await??;
    sqlx::query("UPDATE downloads SET state = 'failed', message = 'Upgrade discarded', staged = '{}' WHERE id = $1 AND state = 'upgrade'")
        .bind(id)
        .execute(&s.db)
        .await?;
    Ok(Redirect::to("/downloads").into_response())
}

async fn staging_dir(db: &PgPool, id: i64) -> anyhow::Result<PathBuf> {
    Ok(PathBuf::from(library::library_path(db).await?).join(library::UPGRADES_DIR).join(id.to_string()))
}

/// Pins files to the album the user picked, like a review-queue decision: the next scan fills in tags and
/// keeps the match even when the files' own tags name another album.
async fn pin(db: impl sqlx::PgExecutor<'_>, paths: &[String], rg: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO files (path, size, format, manual_release_group_id)
         SELECT p, 0, '', $2 FROM UNNEST($1::text[]) p
         ON CONFLICT (path) DO UPDATE SET manual_release_group_id = $2",
    )
    .bind(paths)
    .bind(rg)
    .execute(db)
    .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct DownloadRow {
    id: i64,
    album_id: i64,
    album: String,
    artist_id: i64,
    artist: String,
    state: String,
    message: String,
}

#[derive(Template)]
#[template(path = "downloads_list.html")]
struct DownloadsList {
    torrents: Vec<(Torrent, Option<DownloadRow>)>,
    /// Clients that could not be reached, or a hint when none is set up.
    errors: Vec<String>,
}

/// htmx fragment, polled every 3s by the page.
async fn list(_: User, State(s): State<AppState>) -> Result<Response, AppError> {
    let (torrents, mut errors) = all_items(&s.db).await?;
    if errors.is_empty() && ClientRow::enabled(&s.db).await?.is_empty() {
        errors.push("No download client is set up; add one under Download clients.".into());
    }
    let rows: Vec<DownloadRow> = sqlx::query_as(
        "SELECT d.id, r.id AS album_id, r.title AS album, a.id AS artist_id, a.name AS artist, d.state, d.message
         FROM downloads d JOIN release_groups r ON r.id = d.release_group_id JOIN artists a ON a.id = r.artist_id",
    )
    .fetch_all(&s.db)
    .await?;
    let mut rows: HashMap<i64, DownloadRow> = rows.into_iter().map(|r| (r.id, r)).collect();
    let torrents = torrents.into_iter().map(|(_, t)| {
        let row = t.download_id().and_then(|id| rows.remove(&id));
        (t, row)
    });
    render(DownloadsList { torrents: torrents.collect(), errors })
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
    Ok((items, errors))
}

/// The user confirms a download whose files didn't look like the album: import it as that album.
async fn import_anyway(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let client: Option<i64> = sqlx::query_scalar("SELECT client_id FROM downloads WHERE id = $1").bind(id).fetch_one(&s.db).await?;
    let c = ClientRow::all(&s.db).await?.into_iter().find(|c| Some(c.id) == client).context("its download client was removed")?;
    let items = c.connect().await?.items(&s.db, c.id).await?;
    let t = items.into_iter().find(|t| t.download_id() == Some(id)).with_context(|| format!("it is gone from {}", c.name))?;
    finish(&s.db, id, &t.content_path, true).await?;
    Ok(Redirect::to("/downloads").into_response())
}

#[derive(serde::Deserialize)]
struct RemoveForm {
    #[serde(default)]
    delete_files: bool,
    /// Keep it as failed and "Ignored", so searches never pick this torrent again, for any album.
    #[serde(default)]
    ignore: bool,
}

/// Takes a download off its client (optionally with its data) and forgets it, so auto-search may grab the album again;
/// with `ignore` it is kept as failed and "Ignored" instead, so that torrent is never sent again. Already imported library files are hardlinks and stay.
async fn remove(_: User, State(s): State<AppState>, Path(id): Path<i64>, axum::Form(f): axum::Form<RemoveForm>) -> Result<Response, AppError> {
    take_off(&s.db, id, f.delete_files).await?;
    let sql = if f.ignore {
        "UPDATE downloads SET state = 'failed', message = 'Ignored' WHERE id = $1"
    } else {
        "DELETE FROM downloads WHERE id = $1"
    };
    sqlx::query(sql).bind(id).execute(&s.db).await?;
    Ok(Redirect::to("/downloads").into_response())
}

/// Takes a download off its client, marks it failed (so its release is never picked again) and searches the album anew.
async fn retry(_: User, State(s): State<AppState>, Path(id): Path<i64>, axum::Form(f): axum::Form<RemoveForm>) -> Result<Response, AppError> {
    take_off(&s.db, id, f.delete_files).await?;
    let album: i64 = sqlx::query_scalar("UPDATE downloads SET state = 'failed', message = 'Retried with a new search' WHERE id = $1 RETURNING release_group_id")
        .bind(id)
        .fetch_one(&s.db)
        .await?;
    tokio::spawn(async move {
        if let Err(e) = search_wanted(&s.db, true, None, Some(album)).await {
            tracing::warn!("retrying download {id}: {e:#}");
        }
    });
    Ok(Redirect::to("/downloads").into_response())
}

/// Removes download `id` from its client; a client removed from Zuppa has nothing left to cancel.
async fn take_off(db: &PgPool, id: i64, delete_files: bool) -> anyhow::Result<()> {
    let (client, link): (Option<i64>, String) =
        sqlx::query_as("SELECT client_id, link FROM downloads WHERE id = $1").bind(id).fetch_one(db).await?;
    if let Some(c) = ClientRow::all(db).await?.into_iter().find(|c| Some(c.id) == client) {
        c.connect().await?.remove(id, &link, delete_files).await?;
    }
    Ok(())
}

/// Checks the download clients every 30s and imports downloads that finished; searches wanted albums every 6h when enabled.
pub fn start(db: PgPool) {
    let db2 = db.clone();
    tokio::spawn(async move {
        loop {
            if let Err(e) = search_wanted(&db2, false, None, None).await {
                tracing::warn!("searching wanted albums: {e:#}");
            }
            let hours = library::setting_num(&db2, SEARCH_HOURS, 6u64).await.unwrap_or(6).max(1);
            tokio::time::sleep(Duration::from_secs(hours * 3600)).await;
        }
    });
    tokio::spawn(async move {
        loop {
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
pub(crate) const CHECK_SECS: &str = "downloads.check_secs";

/// Monitored, released albums with no matched files and no download that's running, imported or waiting
/// for review (failed ones are retried): sends each one's best-scored result to a download client.
/// With "Upgrade until" set on the active profile, also albums whose worst file is below it: only a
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
    let wanted: Vec<(i64, String)> = sqlx::query_as(
        "SELECT r.id, r.title FROM release_groups r
         WHERE (r.monitored OR $2::bigint IS NOT NULL) AND ($1::bigint IS NULL OR r.artist_id = $1) AND ($2::bigint IS NULL OR r.id = $2)
           AND r.first_release_date <> '' AND r.first_release_date <= to_char(now(), 'YYYY-MM-DD')
           AND NOT EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id)
           AND NOT EXISTS (SELECT 1 FROM downloads d WHERE d.release_group_id = r.id AND d.state <> 'failed')
         ORDER BY r.id",
    )
    .bind(artist)
    .bind(album)
    .fetch_all(db)
    .await?;
    let quality = crate::settings::active_quality(db).await?;
    // (album, title, rank of its worst file; None = not an upgrade)
    let mut todo: Vec<(i64, String, Option<usize>)> = wanted.into_iter().map(|(id, t)| (id, t, None)).collect();
    if let Some(cutoff) = quality.upgrade_until.and_then(|u| quality.formats.iter().find(|f| f.id == u)).map(|f| quality.rank(f)) {
        let have: Vec<(i64, String)> = sqlx::query_as(
            "SELECT r.id, r.title FROM release_groups r
             WHERE (r.monitored OR $2::bigint IS NOT NULL) AND ($1::bigint IS NULL OR r.artist_id = $1) AND ($2::bigint IS NULL OR r.id = $2)
               AND EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id)
               AND NOT EXISTS (SELECT 1 FROM downloads d WHERE d.release_group_id = r.id AND d.state IN ('downloading', 'review', 'upgrade'))
             ORDER BY r.id",
        )
        .bind(artist)
        .bind(album)
        .fetch_all(db)
        .await?;
        for (id, title) in have {
            match album_rank(db, &quality, id).await? {
                Some(worst) if worst > cutoff => todo.push((id, title, Some(worst))),
                _ => {}
            }
        }
    }
    let total = todo.len();
    *PROGRESS.lock().unwrap() = Some((0, total));
    for (i, (id, title, worst)) in todo.into_iter().enumerate() {
        let note = search_one(db, &quality, id, worst).await?;
        tracing::info!("auto search: {title}: {note}");
        *PROGRESS.lock().unwrap() = Some((i + 1, total));
        // Be gentle with indexers.
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
    Ok(())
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
    let files: i64 = sqlx::query_scalar("SELECT count(*) FROM files WHERE release_group_id = $1")
    .bind(id)
    .fetch_one(db)
    .await?;
    let quality = crate::settings::active_quality(db).await?;
    let mut worst = None;
    if files > 0 {
        let cutoff = quality.upgrade_until.and_then(|u| quality.formats.iter().find(|f| f.id == u)).map(|f| quality.rank(f));
        match (cutoff, album_rank(db, &quality, id).await?) {
            (Some(c), Some(w)) if w > c => worst = Some(w),
            _ => return Ok("Its files already meet your quality profile".into()),
        }
    }
    search_one(db, &quality, id, worst).await
}

/// Searches one album, sends its best usable result, and saves what happened in plain words on the album.
async fn search_one(db: &PgPool, quality: &crate::sources::torznab::Quality, id: i64, worst: Option<usize>) -> anyhow::Result<String> {
    let (results, errors) = library::search_album(db, id).await?;
    let failed: Vec<String> = sqlx::query_scalar("SELECT link FROM downloads WHERE state = 'failed' AND (release_group_id = $1 OR message = 'Ignored')")
        .bind(id)
        .fetch_all(db)
        .await?;
    let total = results.len();
    let rejected = results.iter().find_map(|(s, r)| s.as_ref().err().map(|why| (r.title.clone(), why.clone())));
    // Scored means allowed by the active quality profile (see torznab::score); skip releases
    // that already failed for this album, and torrents ignored for any album.
    let best = results
        .into_iter()
        .filter(|(_, r)| !failed.contains(&r.link))
        // An upgrade must be strictly better than the album's worst file.
        .filter(|(_, r)| worst.is_none_or(|w| quality.detect(&r.title).is_some_and(|f| quality.rank(f) < w)))
        .find_map(|(score, r)| score.ok().map(|_| r));
    let note = match best {
        Some(r) => match library::send(db, id, &r.title, &r.link).await {
            Ok(()) => format!("Sent “{}”", r.title),
            Err(e) => format!("Found “{}” but sending it failed: {e:#}", r.title),
        },
        None => nothing_usable(total, rejected.as_ref().map(|(t, w)| (t.as_str(), w.as_str())), worst.is_some(), errors.len()),
    };
    sqlx::query("UPDATE release_groups SET last_search_at = now(), last_search_note = $2 WHERE id = $1")
        .bind(id)
        .bind(&note)
        .execute(db)
        .await?;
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
pub(crate) async fn album_rank(db: &PgPool, q: &crate::sources::torznab::Quality, album: i64) -> anyhow::Result<Option<usize>> {
    let files: Vec<(String, Option<i32>, Option<i32>)> =
        sqlx::query_as("SELECT format, bitrate, bit_depth FROM files WHERE release_group_id = $1").bind(album).fetch_all(db).await?;
    let mut worst = None;
    for (ext, br, bd) in &files {
        let Some(f) = q.file_format(ext, *br, *bd) else { return Ok(None) };
        worst = worst.max(Some(q.rank(f)));
    }
    Ok(worst)
}

async fn check(db: &PgPool) -> anyhow::Result<()> {
    let (items, errors) = all_items(db).await?;
    for e in errors {
        tracing::warn!("download client {e}");
    }
    let waiting: Vec<(i64, Option<i64>)> =
        sqlx::query_as("SELECT id, client_id FROM downloads WHERE state = 'downloading'").fetch_all(db).await?;
    for (client, t) in items {
        match t.download_id() {
            // Match the client too: another instance may hold a torrent with the same tag.
            Some(id) if t.done() && waiting.contains(&(id, Some(client))) => finish(db, id, &t.content_path, false).await?,
            _ => {}
        }
    }
    Ok(())
}

/// Imports one download and saves the outcome in its row.
async fn finish(db: &PgPool, id: i64, content_path: &str, force: bool) -> anyhow::Result<()> {
    let (state, message) = match import(db, id, content_path, force).await {
        Ok(Ok((msg, true))) => ("upgrade", msg),
        Ok(Ok((msg, false))) => ("imported", msg),
        Ok(Err(why)) => ("review", why),
        Err(e) => ("failed", format!("{e:#}")),
    };
    tracing::info!("download {id}: {state}: {message}");
    sqlx::query("UPDATE downloads SET state = $2, message = $3 WHERE id = $1")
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
        _ => ("attention", "Download failed"),
    };
    crate::notify::send(db, event, format!("{title}: {artist} – {album}"), message);
    Ok(())
}

/// Hardlinks the download's audio files into the library under the rename template, so the torrent keeps
/// seeding. Ok(Err(why)) = not imported because the files don't look like the album (unless `force`).
/// When the album already has files it's an upgrade: the files go to a staging folder instead and wait
/// for Replace (Ok(Ok((msg, true)))), so the library is never touched without confirmation.
// shortcut: qBittorrent's paths are used as Zuppa sees them; both containers must mount downloads at the same path.
async fn import(db: &PgPool, id: i64, content_path: &str, force: bool) -> anyhow::Result<Result<(String, bool), String>> {
    let (rg, artist, album, mbid, date): (i64, String, String, String, String) = sqlx::query_as(
        "SELECT r.id, a.name, r.title, r.mbid::text, r.first_release_date
         FROM downloads d JOIN release_groups r ON r.id = d.release_group_id JOIN artists a ON a.id = r.artist_id WHERE d.id = $1",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    let root = library::library_path(db).await?;
    let upgrade: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM files WHERE release_group_id = $1)").bind(rg).fetch_one(db).await?;
    let stage = staging_dir(db, id).await?;
    let template = library::setting(db, "library.rename_template").await?.unwrap_or_else(|| library::DEFAULT_TEMPLATE.into());
    let src = PathBuf::from(content_path);
    let done = tokio::task::spawn_blocking(move || {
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
        let tagged: Vec<_> = files.into_iter().map(|(p, _, ext)| {
            let t = library::read_tags(p.as_ref());
            (p, ext, t)
        }).collect();
        if !force {
            let off = tagged.iter().filter(|(_, _, t)| !belongs(t, &album, &mbid)).count();
            if off > 0 {
                return Ok(Err(format!("{off} of {} files are not tagged as {album}", tagged.len())));
            }
        }
        let mut plan = Vec::new();
        let mut taken = std::collections::HashSet::new();
        for (p, ext, t) in &tagged {
            let stem = std::path::Path::new(p).file_stem().and_then(|s| s.to_str()).unwrap_or("");
            let fields = PathFields {
                artist: &artist,
                album: &album,
                year: date.get(..4).unwrap_or(""),
                disc: t.disc.unwrap_or(1),
                track: t.track.unwrap_or(0),
                title: t.title.as_deref().unwrap_or(stem),
            };
            let target = PathBuf::from(&root).join(library::render_path(&template, &fields, ext));
            // An upgrade may land on the album's old paths; Replace checks those when it runs.
            anyhow::ensure!(upgrade || !target.exists(), "{} already exists", target.display());
            anyhow::ensure!(taken.insert(target.clone()), "two files would go to {}", target.display());
            let name = target.file_name().context("no file name")?.to_string_lossy();
            let to = if upgrade { stage.join(format!("{:03}-{name}", plan.len())) } else { target.clone() };
            plan.push((p, to, t, target));
        }
        for (from, to, t, _) in &plan {
            let dir = to.parent().context("no parent folder")?;
            std::fs::create_dir_all(dir).with_context(|| format!("creating folder {}", dir.display()))?;
            // Hardlink so the torrent keeps seeding; copy when downloads and library are on different filesystems.
            if std::fs::hard_link(from, to).is_err() {
                std::fs::copy(from, to).with_context(|| format!("copying {from} to {}", to.display()))?;
            }
            // Fix album and album artist to the MusicBrainz names; apply_one unlinks first, so the torrent's copy stays as it was.
            let tags: Vec<_> = [("Album artist", &t.album_artist, &artist), ("Album", &t.album, &album)]
                .into_iter()
                .filter(|(_, cur, new)| cur.as_deref() != Some(new.as_str()))
                .map(|(k, cur, new)| (k, cur.clone().unwrap_or_default(), new.clone()))
                .collect();
            if !tags.is_empty() {
                let row = library::PreviewRow { from: to.to_string_lossy().into_owned(), to: None, tags, confidence: 1.0 };
                library::apply_one(&row).with_context(|| format!("tagging {}", to.display()))?;
            }
        }
        let dir = plan[0].3.parent().map(|d| d.display().to_string()).unwrap_or_default();
        let msg = if upgrade {
            format!("Upgrade ready: {} files for {dir}", plan.len())
        } else {
            format!("{} files imported to {dir}", plan.len())
        };
        let s = |p: &PathBuf| p.to_string_lossy().into_owned();
        let (staged, targets) = plan.iter().map(|(_, to, _, target)| (s(to), s(target))).unzip::<_, _, Vec<_>, Vec<_>>();
        Ok(Ok((msg, staged, targets)))
    })
    .await??;
    let (msg, staged, targets) = match done {
        Ok(v) => v,
        Err(why) => return Ok(Err(why)),
    };
    if upgrade {
        sqlx::query("UPDATE downloads SET staged = $2, targets = $3 WHERE id = $1").bind(id).bind(&staged).bind(&targets).execute(db).await?;
    } else {
        // shortcut: a library scan already running when this lands may drop these rows (they get no pin then,
        // only the normal matching); re-pin per path after scans if that shows up.
        pin(db, &targets, rg).await?;
    }
    Ok(Ok((msg, upgrade)))
}

/// A file belongs to the album when its MusicBrainz release-group tag is that album,
/// or its album tag names it (ignoring case, accents and punctuation).
fn belongs(t: &library::Tags, album: &str, mbid: &str) -> bool {
    t.mb_release_group_id.as_deref().is_some_and(|g| g.eq_ignore_ascii_case(mbid))
        || t.album.as_deref().is_some_and(|a| words(a) == words(album))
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

#[cfg(test)]
mod tests {
    use crate::library::Tags;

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
        let tag = |album: Option<&str>, rg: Option<&str>| Tags {
            album: album.map(Into::into),
            mb_release_group_id: rg.map(Into::into),
            ..Default::default()
        };
        assert!(super::belongs(&tag(Some("Ágætis byrjun!"), None), "Agætis Byrjun", mbid));
        assert!(super::belongs(&tag(Some("Other"), Some(&mbid.to_uppercase())), "Album", mbid));
        assert!(!super::belongs(&tag(Some("Album (Live)"), None), "Album", mbid));
        assert!(!super::belongs(&tag(None, None), "Album", mbid));
    }
}
