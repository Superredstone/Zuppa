//! Artists (MusicBrainz search/add), album monitoring and the library scanner.
use askama::Template;
use axum::{
    Form, Router,
    extract::{Path, Query, State},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;
use sqlx::PgPool;
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;

use crate::{AppError, AppState, auth::User, metadata::musicbrainz as mb, render};

const AUDIO: &[&str] = &["flac", "mp3", "m4a", "ogg", "opus", "wav", "wv", "ape", "aiff", "aif"];
static SCANNING: AtomicBool = AtomicBool::new(false);

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/artists", get(artists).post(add_artist))
        .route("/artists/{id}", get(artist))
        .route("/albums/{id}/monitor", post(toggle_monitor))
        .route("/library", get(library).post(scan_library))
}

#[derive(sqlx::FromRow)]
struct ArtistRow {
    id: i64,
    name: String,
    disambiguation: String,
    albums: i64,
    monitored: i64,
}

#[derive(Template)]
#[template(path = "artists.html")]
struct ArtistsPage {
    user: Option<User>,
    q: String,
    artists: Vec<ArtistRow>,
    results: Vec<mb::Artist>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: String,
}

async fn artists(user: User, State(s): State<AppState>, Query(sq): Query<SearchQuery>) -> Result<Response, AppError> {
    let artists = sqlx::query_as(
        "SELECT a.id, a.name, a.disambiguation, count(r.id) AS albums, count(r.id) FILTER (WHERE r.monitored) AS monitored
         FROM artists a LEFT JOIN release_groups r ON r.artist_id = a.id
         GROUP BY a.id ORDER BY a.sort_name",
    )
    .fetch_all(&s.db)
    .await?;
    let q = sq.q.trim().to_owned();
    let (mut results, mut error) = (Vec::new(), None);
    if !q.is_empty() {
        match mb::search_artists(&q).await {
            Ok(r) => results = r,
            Err(e) => error = Some(format!("{e:#}")),
        }
    }
    render(ArtistsPage { user: Some(user), q, artists, results, error })
}

#[derive(Deserialize)]
struct AddForm {
    mbid: Uuid,
}

/// Name and albums come from MusicBrainz, not the form.
async fn add_artist(_: User, State(s): State<AppState>, Form(f): Form<AddForm>) -> Result<Response, AppError> {
    if let Some(id) = sqlx::query_scalar::<_, i64>("SELECT id FROM artists WHERE mbid = $1")
        .bind(f.mbid)
        .fetch_optional(&s.db)
        .await?
    {
        return Ok(Redirect::to(&format!("/artists/{id}")).into_response());
    }
    let a = mb::artist(&f.mbid).await?;
    let groups = mb::release_groups(&f.mbid).await?;

    let mut tx = s.db.begin().await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO artists (mbid, name, sort_name, disambiguation) VALUES ($1, $2, $3, $4) RETURNING id",
    )
    .bind(f.mbid)
    .bind(&a.name)
    .bind(&a.sort_name)
    .bind(&a.disambiguation)
    .fetch_one(&mut *tx)
    .await?;
    for g in groups {
        sqlx::query(
            "INSERT INTO release_groups (mbid, artist_id, title, primary_type, first_release_date)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (mbid) DO NOTHING",
        )
        .bind(Uuid::parse_str(&g.id)?)
        .bind(id)
        .bind(&g.title)
        .bind(g.primary_type.unwrap_or_default())
        .bind(&g.first_release_date)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Redirect::to(&format!("/artists/{id}")).into_response())
}

#[derive(sqlx::FromRow)]
struct AlbumRow {
    id: i64,
    title: String,
    primary_type: String,
    first_release_date: String,
    monitored: bool,
}

#[derive(Template)]
#[template(path = "artist.html")]
struct ArtistPage {
    user: Option<User>,
    name: String,
    disambiguation: String,
    albums: Vec<AlbumRow>,
}

async fn artist(user: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let Some((name, disambiguation)) =
        sqlx::query_as::<_, (String, String)>("SELECT name, disambiguation FROM artists WHERE id = $1")
            .bind(id)
            .fetch_optional(&s.db)
            .await?
    else {
        return Ok(Redirect::to("/artists").into_response());
    };
    let albums = sqlx::query_as(
        "SELECT id, title, primary_type, first_release_date, monitored FROM release_groups
         WHERE artist_id = $1 ORDER BY first_release_date, title",
    )
    .bind(id)
    .fetch_all(&s.db)
    .await?;
    render(ArtistPage { user: Some(user), name, disambiguation, albums })
}

async fn toggle_monitor(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let artist: Option<i64> =
        sqlx::query_scalar("UPDATE release_groups SET monitored = NOT monitored WHERE id = $1 RETURNING artist_id")
            .bind(id)
            .fetch_optional(&s.db)
            .await?;
    Ok(Redirect::to(&artist.map_or("/artists".into(), |a| format!("/artists/{a}"))).into_response())
}

#[derive(Template)]
#[template(path = "library.html")]
struct LibraryPage {
    user: Option<User>,
    path: String,
    last_scan: String,
    scanning: bool,
    formats: Vec<(String, i64)>,
}

async fn setting(db: &PgPool, key: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT value FROM settings WHERE key = $1").bind(key).fetch_optional(db).await
}

async fn set_setting(db: &PgPool, key: &str, value: &str) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO settings (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = $2")
        .bind(key)
        .bind(value)
        .execute(db)
        .await
        .map(drop)
}

async fn library(user: User, State(s): State<AppState>) -> Result<Response, AppError> {
    let formats = sqlx::query_as("SELECT format, count(*) FROM files GROUP BY format ORDER BY count(*) DESC")
        .fetch_all(&s.db)
        .await?;
    render(LibraryPage {
        user: Some(user),
        path: setting(&s.db, "library.path").await?.unwrap_or_else(|| "/data/music".into()),
        last_scan: setting(&s.db, "library.last_scan").await?.unwrap_or_default(),
        scanning: SCANNING.load(Ordering::SeqCst),
        formats,
    })
}

#[derive(Deserialize)]
struct ScanForm {
    path: String,
}

/// Read-only: lists files, never changes them.
async fn scan_library(_: User, State(s): State<AppState>, Form(f): Form<ScanForm>) -> Result<Response, AppError> {
    let path = f.path.trim().to_owned();
    set_setting(&s.db, "library.path", &path).await?;
    if !SCANNING.swap(true, Ordering::SeqCst) {
        tokio::spawn(async move {
            let msg = match scan(&s.db, path.into()).await {
                Ok(n) => format!("{n} audio files found at {}", chrono::Local::now().format("%Y-%m-%d %H:%M")),
                Err(e) => format!("Scan failed: {e:#}"),
            };
            tracing::info!("library scan: {msg}");
            if let Err(e) = set_setting(&s.db, "library.last_scan", &msg).await {
                tracing::error!("saving scan result: {e}");
            }
            SCANNING.store(false, Ordering::SeqCst);
        });
    }
    Ok(Redirect::to("/library").into_response())
}

/// Syncs the `files` table with the audio files under `root`.
async fn scan(db: &PgPool, root: std::path::PathBuf) -> anyhow::Result<usize> {
    let found = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        walk(&root, &mut out)?;
        anyhow::Ok(out)
    })
    .await??;
    let (mut paths, mut sizes, mut formats) = (Vec::new(), Vec::new(), Vec::new());
    for (p, size, fmt) in &found {
        paths.push(p.clone());
        sizes.push(*size);
        formats.push(fmt.clone());
    }
    let mut tx = db.begin().await?;
    sqlx::query(
        "INSERT INTO files (path, size, format) SELECT * FROM UNNEST($1::text[], $2::bigint[], $3::text[])
         ON CONFLICT (path) DO UPDATE SET size = EXCLUDED.size, format = EXCLUDED.format, seen_at = now()",
    )
    .bind(&paths)
    .bind(&sizes)
    .bind(&formats)
    .execute(&mut *tx)
    .await?;
    // now() is fixed for the transaction, so every file seen above has seen_at = now().
    sqlx::query("DELETE FROM files WHERE seen_at < now()").execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(found.len())
}

/// Collects (path, size, format) of audio files. Unreadable subfolders are skipped with a warning.
fn walk(dir: &std::path::Path, out: &mut Vec<(String, i64, String)>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            if let Err(e) = walk(&path, out) {
                tracing::warn!("skipping {}: {e}", path.display());
            }
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
        let Some(ext) = ext.filter(|e| ft.is_file() && AUDIO.contains(&e.as_str())) else { continue };
        let Some(p) = path.to_str() else {
            tracing::warn!("skipping non-UTF-8 path {}", path.display());
            continue;
        };
        out.push((p.to_owned(), entry.metadata()?.len() as i64, ext));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn walk_finds_audio_only() {
        let root = std::env::temp_dir().join(format!("zuppa-walk-{}", std::process::id()));
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/1.FLAC"), b"x").unwrap();
        std::fs::write(root.join("a/cover.jpg"), b"x").unwrap();
        std::fs::write(root.join("2.mp3"), b"xy").unwrap();
        let mut out = Vec::new();
        super::walk(&root, &mut out).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        out.sort();
        assert_eq!(out.len(), 2);
        assert!(out[0].0.ends_with("2.mp3") && out[0].1 == 2 && out[0].2 == "mp3");
        assert_eq!(out[1].2, "flac");
    }
}
