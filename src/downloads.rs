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
}

async fn page(user: User) -> Result<Response, AppError> {
    render(DownloadsPage { user: Some(user) })
}

#[derive(sqlx::FromRow)]
struct DownloadRow {
    id: i64,
    album: String,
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
        "SELECT d.id, r.title AS album, d.state, d.message FROM downloads d JOIN release_groups r ON r.id = d.release_group_id",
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
async fn all_items(db: &PgPool) -> anyhow::Result<(Vec<(i64, Torrent)>, Vec<String>)> {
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
pub(crate) const MIN_SCORE: &str = "search.min_score";
pub(crate) const CHECK_SECS: &str = "downloads.check_secs";

/// Monitored, released albums with no matched files and no download that's running, imported or waiting
/// for review (failed ones are retried): sends each one's best-scored result to a download client.
/// `manual` skips the `search.auto` check; `artist`/`album` narrow the search (an album is searched even if unmonitored).
pub(crate) async fn search_wanted(db: &PgPool, manual: bool, artist: Option<i64>, album: Option<i64>) -> anyhow::Result<()> {
    // One run at a time: the 6h loop and a Settings save can both start one.
    static RUNNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let Ok(_running) = RUNNING.try_lock() else { return Ok(()) };
    if !manual && library::setting(db, AUTO_SEARCH).await?.as_deref() != Some("on") {
        return Ok(());
    }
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
    let min = library::setting_num(db, MIN_SCORE, 100i32).await?;
    for (id, title) in wanted {
        let (results, errors) = library::search_album(db, id).await?;
        let failed: Vec<String> = sqlx::query_scalar("SELECT link FROM downloads WHERE state = 'failed' AND (release_group_id = $1 OR message = 'Ignored')")
            .bind(id)
            .fetch_all(db)
            .await?;
        // Default 100+ means a recognized audio format (see torznab::score); skip unlabeled or video releases,
        // releases that already failed for this album, and torrents ignored for any album.
        let best = results
            .into_iter()
            .filter(|(_, r)| !failed.contains(&r.link))
            .find_map(|(score, r)| score.filter(|s| *s >= min).map(|_| r));
        match best {
            Some(r) => match library::send(db, id, &r.title, &r.link).await {
                Ok(()) => tracing::info!("auto search: sent {} for {title}", r.title),
                Err(e) => tracing::warn!("auto search: sending {} for {title}: {e:#}", r.title),
            },
            None => tracing::info!("auto search: nothing usable for {title} {errors:?}"),
        }
        // Be gentle with indexers.
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
    Ok(())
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
        Ok(Ok(msg)) => ("imported", msg),
        Ok(Err(why)) => ("review", why),
        Err(e) => ("failed", format!("{e:#}")),
    };
    tracing::info!("download {id}: {state}: {message}");
    sqlx::query("UPDATE downloads SET state = $2, message = $3 WHERE id = $1")
        .bind(id)
        .bind(state)
        .bind(message)
        .execute(db)
        .await?;
    if state == "imported" {
        crate::jobs::enqueue_once(db, "library_scan", serde_json::Value::Null).await?;
    }
    Ok(())
}

/// Hardlinks the download's audio files into the library under the rename template, so the torrent keeps
/// seeding. Ok(Err(why)) = not imported because the files don't look like the album (unless `force`).
// shortcut: qBittorrent's paths are used as Zuppa sees them; both containers must mount downloads at the same path.
async fn import(db: &PgPool, id: i64, content_path: &str, force: bool) -> anyhow::Result<Result<String, String>> {
    let (rg, artist, album, mbid, date): (i64, String, String, String, String) = sqlx::query_as(
        "SELECT r.id, a.name, r.title, r.mbid::text, r.first_release_date
         FROM downloads d JOIN release_groups r ON r.id = d.release_group_id JOIN artists a ON a.id = r.artist_id WHERE d.id = $1",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    let root = library::library_path(db).await?;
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
            let to = PathBuf::from(&root).join(library::render_path(&template, &fields, ext));
            anyhow::ensure!(!to.exists(), "{} already exists", to.display());
            anyhow::ensure!(taken.insert(to.clone()), "two files would go to {}", to.display());
            plan.push((p, to, t));
        }
        for (from, to, t) in &plan {
            std::fs::create_dir_all(to.parent().context("no parent folder")?).context("creating folder")?;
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
        let dir = plan[0].1.parent().map(|d| d.display().to_string()).unwrap_or_default();
        let msg = format!("{} files imported to {dir}", plan.len());
        let paths = plan.into_iter().map(|(_, to, _)| to.to_string_lossy().into_owned()).collect::<Vec<_>>();
        Ok(Ok((msg, paths)))
    })
    .await??;
    let (msg, paths) = match done {
        Ok(v) => v,
        Err(why) => return Ok(Err(why)),
    };
    // The user picked this album for the download, so pin it like a review-queue decision: the next scan
    // fills in tags and keeps the match even when the files' own tags name another album.
    // shortcut: a library scan already running when this lands may drop these rows (they get no pin then,
    // only the normal matching); re-pin per path after scans if that shows up.
    sqlx::query(
        "INSERT INTO files (path, size, format, manual_release_group_id)
         SELECT p, 0, '', $2 FROM UNNEST($1::text[]) p
         ON CONFLICT (path) DO UPDATE SET manual_release_group_id = $2",
    )
    .bind(&paths)
    .bind(rg)
    .execute(db)
    .await?;
    Ok(Ok(msg))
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
