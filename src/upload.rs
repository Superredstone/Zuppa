//! Music uploaded from the browser: files wait in a batch folder until the user has picked an album for them.
use anyhow::Context;
use askama::Template;
use axum::{
    Form, Router,
    extract::{DefaultBodyLimit, Multipart, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use sqlx::PgPool;
use std::path::PathBuf;
use uuid::Uuid;

use crate::{
    AppError, AppState,
    auth::User,
    downloads,
    external::{self, Album},
    library::{self, Tags},
    render,
    sources::torznab::words,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/upload", get(page))
        // Files are streamed to disk, so albums in high resolution need no size limit.
        .route("/upload/{batch}", get(sort).post(receive).layer(DefaultBodyLimit::disable()))
        .route("/upload/{batch}/albums", get(albums))
        .route("/upload/{batch}/card", post(card))
        .route("/upload/{batch}/import", post(import))
        .route("/upload/{batch}/delete", post(delete))
}

/// Uploads wait next to staged upgrades: scans and the watcher skip that folder, and it is on the library's
/// filesystem, so importing them is a hardlink. Each file gets its own `<batch>/<id>/` folder, as names may repeat.
async fn uploads_dir(db: &PgPool) -> anyhow::Result<PathBuf> {
    Ok(PathBuf::from(library::library_path(db).await?).join(library::UPGRADES_DIR).join("uploads"))
}

async fn batch_dir(db: &PgPool, batch: Uuid) -> anyhow::Result<PathBuf> {
    Ok(uploads_dir(db).await?.join(batch.to_string()))
}

/// An upload whose files were not all imported yet.
struct Unfinished {
    batch: Uuid,
    /// One of its files, to recognize it by.
    name: String,
    files: usize,
    size: i64,
}

#[derive(Template)]
#[template(path = "upload.html")]
struct UploadPage {
    user: Option<User>,
    batch: Uuid,
    unfinished: Vec<Unfinished>,
    accept: String,
}

async fn page(user: User, State(s): State<AppState>) -> Result<Response, AppError> {
    let dir = uploads_dir(&s.db).await?;
    let unfinished = tokio::task::spawn_blocking(move || unfinished(&dir)).await?;
    let accept = library::AUDIO.iter().map(|e| format!(".{e}")).collect::<Vec<_>>().join(",");
    render(UploadPage { user: Some(user), batch: Uuid::new_v4(), unfinished, accept })
}

fn unfinished(dir: &std::path::Path) -> Vec<Unfinished> {
    // No folder yet: nothing was ever uploaded.
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries
        .flatten()
        .filter_map(|e| {
            let batch = e.file_name().to_str()?.parse().ok()?;
            let mut files = Vec::new();
            let _ = library::walk(&e.path(), &mut files);
            let name = files.first().map(|(p, ..)| base_name(p).to_owned()).unwrap_or_default();
            Some(Unfinished { batch, name, files: files.len(), size: files.iter().map(|f| f.1).sum() })
        })
        .collect()
}

fn base_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or_default()
}

/// The name to store an uploaded file under, without any folders; None if it isn't audio.
fn audio_name(name: &str) -> Option<&str> {
    let name = base_name(name);
    let ext = std::path::Path::new(name).extension()?.to_str()?.to_ascii_lowercase();
    library::AUDIO.contains(&ext.as_str()).then_some(name)
}

/// Takes one file. The page shows an error's text next to that file; anything but 204 is a failure to it,
/// as an expired login answers with the login page.
async fn receive(_: User, State(s): State<AppState>, Path(batch): Path<Uuid>, form: Multipart) -> Result<Response, AppError> {
    Ok(match save(&s.db, batch, form).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => {
            tracing::warn!("receiving an upload: {e:#}");
            (StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")).into_response()
        }
    })
}

/// Deletes a file's folder unless it arrived whole, also when the browser goes away and the request is dropped.
struct Incoming {
    dir: PathBuf,
    whole: bool,
}

impl Drop for Incoming {
    fn drop(&mut self) {
        if !self.whole {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

async fn save(db: &PgPool, batch: Uuid, mut form: Multipart) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut field = form.next_field().await?.context("No file was sent")?;
    let name = audio_name(field.file_name().unwrap_or_default()).context("Not an audio file Zuppa can use")?.to_owned();
    let mut incoming = Incoming { dir: batch_dir(db, batch).await?.join(Uuid::new_v4().to_string()), whole: false };
    library::create_folder(&library::mounted_roots(db).await?, &incoming.dir).context("Could not write to the library folder")?;
    // Not an audio extension, so a half-written file is never listed.
    let part = incoming.dir.join("upload.part");
    let mut file = tokio::fs::File::create(&part).await?;
    while let Some(chunk) = field.chunk().await? {
        file.write_all(&chunk).await.context("Could not save the file")?;
    }
    file.flush().await.context("Could not save the file")?;
    tokio::fs::rename(&part, incoming.dir.join(name)).await.context("Could not save the file")?;
    incoming.whole = true;
    Ok(())
}

struct Song {
    id: Uuid,
    file: String,
    format: String,
    size: i64,
    tags: Tags,
    ticked: bool,
    /// The chosen album already has this track.
    there: bool,
}

impl Song {
    fn stem(&self) -> &str {
        self.file.rsplit_once('.').map_or(&self.file, |(s, _)| s)
    }

    /// The track number importing will use.
    fn track(&self) -> Option<i32> {
        self.tags.track.or_else(|| downloads::leading_number(self.stem()))
    }

    fn title(&self) -> &str {
        self.tags.title.as_deref().unwrap_or(self.stem())
    }
}

fn lacks_tags(t: &Tags) -> bool {
    t.title.is_none() || t.artist.is_none() || t.track.is_none()
}

/// The batch's songs in album order, or only those in `ids`. Ones imported meanwhile are left out.
async fn songs(db: &PgPool, batch: Uuid, ids: Option<Vec<Uuid>>) -> anyhow::Result<Vec<Song>> {
    let dir = batch_dir(db, batch).await?;
    let mut songs = tokio::task::spawn_blocking(move || {
        let ids = ids.unwrap_or_else(|| {
            let entries = std::fs::read_dir(&dir).into_iter().flatten().flatten();
            entries.filter_map(|e| e.file_name().to_str()?.parse().ok()).collect()
        });
        let mut songs = Vec::new();
        for id in ids {
            let mut files = Vec::new();
            let _ = library::walk(&dir.join(id.to_string()), &mut files);
            songs.extend(files.into_iter().map(|(path, size, format)| Song {
                id,
                file: base_name(&path).to_owned(),
                format,
                size,
                tags: library::read_tags(path.as_ref()),
                ticked: true,
                there: false,
            }));
        }
        songs
    })
    .await?;
    songs.sort_by(|a, b| (a.tags.disc, a.track(), &a.file).cmp(&(b.tags.disc, b.track(), &b.file)));
    Ok(songs)
}

/// Songs that look like one album: same album tag, and same album artist if tagged. Untagged ones end up together, last.
fn group(songs: Vec<Song>) -> Vec<Vec<Song>> {
    let mut groups = std::collections::BTreeMap::<_, Vec<Song>>::new();
    for s in songs {
        let key = |t: &Option<String>| words(t.as_deref().unwrap_or_default());
        let album = key(&s.tags.album);
        // Without an album, the artist alone doesn't tell where a song belongs.
        let artist = if album.trim().is_empty() { String::new() } else { key(&s.tags.album_artist) };
        groups.entry((album.trim().is_empty(), artist, album)).or_default().push(s);
    }
    groups.into_values().collect()
}

/// One group of songs and the album they go to.
#[derive(Template)]
#[template(path = "upload_card.html")]
struct Card {
    batch: Uuid,
    songs: Vec<Song>,
    album: Option<Album>,
    /// Files the album has now.
    has: usize,
    error: String,
    /// What the last import did: (state, message, album).
    done: Option<(&'static str, String, Album)>,
    /// Songs just added to the library lack a title, artist or track number.
    needs_tags: bool,
}

impl Card {
    async fn new(db: &PgPool, batch: Uuid, mut songs: Vec<Song>, album: Option<Album>) -> Result<Self, sqlx::Error> {
        let have: Vec<(i32, Option<i32>)> =
            sqlx::query_as("SELECT coalesce(disc, 1), track FROM files WHERE release_group_id = $1").bind(album.as_ref().map(|a| a.id)).fetch_all(db).await?;
        for s in &mut songs {
            s.there = s.track().is_some_and(|t| have.contains(&(s.tags.disc.unwrap_or(1), Some(t))));
            s.ticked &= !s.there;
        }
        Ok(Self { batch, songs, album, has: have.len(), error: String::new(), done: None, needs_tags: false })
    }

    fn all_ticked(&self) -> bool {
        self.songs.iter().all(|s| s.ticked)
    }

    /// "Artist – Album" from the tags of the first song.
    fn tagged(&self) -> String {
        let Some(t) = self.songs.first().map(|s| &s.tags) else { return String::new() };
        let Some(album) = &t.album else { return String::new() };
        match self.artist() {
            Some(a) => format!("{a} – {album}"),
            None => album.clone(),
        }
    }

    fn artist(&self) -> Option<&String> {
        let t = &self.songs.first()?.tags;
        t.album_artist.as_ref().or(t.artist.as_ref())
    }
}

#[derive(Template)]
#[template(path = "upload_sort.html")]
struct SortPage {
    user: Option<User>,
    cards: Vec<Card>,
}

async fn sort(user: User, State(s): State<AppState>, Path(batch): Path<Uuid>) -> Result<Response, AppError> {
    let all = external::every_album(&s.db).await?;
    let mut cards = Vec::new();
    for songs in group(songs(&s.db, batch, None).await?) {
        let tags: Vec<Tags> = songs.iter().map(|s| s.tags.clone()).collect();
        let album = external::suggest(songs[0].stem(), &tags, all.clone()).into_iter().next();
        cards.push(Card::new(&s.db, batch, songs, album).await?);
    }
    render(SortPage { user: Some(user), cards })
}

#[derive(serde::Deserialize)]
struct AlbumQuery {
    #[serde(default)]
    q: String,
}

#[derive(Template)]
#[template(path = "upload_albums.html")]
struct AlbumOptions {
    batch: Uuid,
    q: String,
    albums: Vec<Album>,
}

/// htmx fragment: the album picker's options.
async fn albums(_: User, State(s): State<AppState>, Path(batch): Path<Uuid>, Query(f): Query<AlbumQuery>) -> Result<Response, AppError> {
    let q = f.q.trim().to_owned();
    let albums = if q.is_empty() { Vec::new() } else { external::search(&q, external::every_album(&s.db).await?) };
    render(AlbumOptions { batch, q, albums })
}

/// A card's form: `song` = every song on it, `file` = the ticked ones, `album` = its album, `pick` = a newly picked one.
struct CardForm(Vec<(String, String)>);

impl CardForm {
    fn all<T: std::str::FromStr>(&self, key: &str) -> Vec<T> {
        self.0.iter().filter(|(k, _)| k == key).filter_map(|(_, v)| v.parse().ok()).collect()
    }

    async fn album(&self, db: &PgPool) -> Result<Option<Album>, sqlx::Error> {
        let id = self.all::<i64>("pick").pop().or_else(|| self.all("album").pop());
        Ok(external::every_album(db).await?.into_iter().find(|a| Some(a.id) == id))
    }

    async fn card(&self, db: &PgPool, batch: Uuid, album: Option<Album>) -> anyhow::Result<Card> {
        let mut songs = songs(db, batch, Some(self.all("song"))).await?;
        let ticked = self.all("file");
        for s in &mut songs {
            s.ticked = ticked.contains(&s.id);
        }
        Ok(Card::new(db, batch, songs, album).await?)
    }
}

/// htmx fragment: the card with another album.
async fn card(_: User, State(s): State<AppState>, Path(batch): Path<Uuid>, Form(f): Form<Vec<(String, String)>>) -> Result<Response, AppError> {
    let f = CardForm(f);
    render(f.card(&s.db, batch, f.album(&s.db).await?).await?)
}

/// Imports the ticked songs; the card comes back with the outcome and the songs left on it.
async fn import(_: User, State(s): State<AppState>, Path(batch): Path<Uuid>, Form(f): Form<Vec<(String, String)>>) -> Result<Response, AppError> {
    let f = CardForm(f);
    let album = f.album(&s.db).await?;
    let ids: Vec<Uuid> = f.all("file");
    // Read before importing, which moves the songs away.
    let needs_tags = songs(&s.db, batch, Some(ids.clone())).await?.iter().any(|x| lacks_tags(&x.tags));
    let result = match &album {
        None => Err(anyhow::anyhow!("Pick an album first")),
        Some(_) if ids.is_empty() => Err(anyhow::anyhow!("Tick at least one song")),
        Some(a) => {
            let (db, id, replace) = (s.db.clone(), a.id, f.all::<String>("mode") == ["replace"]);
            // Spawned so that leaving the page can't stop it halfway.
            tokio::spawn(async move { import_songs(&db, batch, &ids, id, replace).await }).await?
        }
    };
    let mut card = f.card(&s.db, batch, album.clone()).await?;
    match (result, album) {
        (Ok((state, message)), Some(a)) => {
            // A staged upgrade isn't in the library yet.
            card.needs_tags = needs_tags && state == "imported";
            card.done = Some((state, message, a));
        }
        (Err(e), _) => {
            tracing::warn!("importing an upload: {e:#}");
            card.error = format!("{e:#}");
        }
        _ => {}
    }
    render(card)
}

/// Moves the songs into a batch of their own and imports that; on an error they go back.
/// Moving first means a double click finds them gone instead of importing them twice.
async fn import_songs(db: &PgPool, batch: Uuid, ids: &[Uuid], album: i64, replace: bool) -> anyhow::Result<(&'static str, String)> {
    let (from, to) = (batch_dir(db, batch).await?, batch_dir(db, Uuid::new_v4()).await?);
    let roots = library::mounted_roots(db).await?;
    library::create_folder(&roots, &to)?;
    let result = async {
        for id in ids {
            tokio::fs::rename(from.join(id.to_string()), to.join(id.to_string())).await.context("A song is no longer here; reload the page")?;
        }
        let title = format!("Uploaded {} {}", ids.len(), if ids.len() == 1 { "song" } else { "songs" });
        downloads::import_upload(db, album, &title, to.to_str().context("non-UTF-8 library path")?, replace).await
    }
    .await;
    if result.is_ok() {
        // The library has its own links to these files now.
        if let Err(e) = tokio::fs::remove_dir_all(&to).await {
            tracing::warn!("deleting {}: {e}", to.display());
        }
    } else {
        // Importing another card may have removed the emptied batch folder.
        let _ = library::create_folder(&roots, &from);
        for id in ids {
            let _ = tokio::fs::rename(to.join(id.to_string()), from.join(id.to_string())).await;
        }
    }
    // Only removes empty folders.
    let _ = tokio::fs::remove_dir(&to).await;
    let _ = tokio::fs::remove_dir(&from).await;
    result
}

/// Deletes the uploaded copies that were not imported.
async fn delete(_: User, State(s): State<AppState>, Path(batch): Path<Uuid>) -> Result<Response, AppError> {
    let dir = batch_dir(&s.db, batch).await?;
    match tokio::fs::remove_dir_all(&dir).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(anyhow::Error::from(e).context(format!("deleting {}", dir.display())).into()),
        _ => {}
    }
    Ok(Redirect::to("/upload").into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_have_no_folders_and_are_audio() {
        assert_eq!(audio_name("CD1/01 - Numb.FLAC"), Some("01 - Numb.FLAC"));
        assert_eq!(audio_name("../../etc/x.mp3"), Some("x.mp3"));
        assert_eq!(audio_name(r"C:\Music\x.mp3"), Some("x.mp3"));
        for bad in ["cover.jpg", "mp3", ".mp3", "a.mp3/", "..", ""] {
            assert_eq!(audio_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn lacks_tags_without_title_artist_or_track() {
        assert!(lacks_tags(&Tags::default()));
        let full = Tags { title: Some("T".into()), artist: Some("A".into()), track: Some(1), ..Default::default() };
        assert!(!lacks_tags(&full));
        for t in [Tags { title: None, ..full.clone() }, Tags { artist: None, ..full.clone() }, Tags { track: None, ..full.clone() }] {
            assert!(lacks_tags(&t));
        }
    }

    #[test]
    fn groups_by_album_with_untagged_last() {
        let song = |file: &str, artist: Option<&str>, album: Option<&str>| Song {
            id: Uuid::new_v4(),
            file: file.into(),
            format: "mp3".into(),
            size: 0,
            tags: Tags { album_artist: artist.map(Into::into), album: album.map(Into::into), ..Default::default() },
            ticked: true,
            there: false,
        };
        let all = vec![
            song("x", Some("A"), None),
            song("1", Some("Björk"), Some("Post")),
            song("y", None, None),
            song("2", Some("bjork"), Some("POST")),
            song("3", Some("Other"), Some("Post")),
        ];
        let names: Vec<Vec<_>> = group(all).into_iter().map(|g| g.into_iter().map(|s| s.file).collect()).collect();
        assert_eq!(names, [vec!["1", "2"], vec!["3"], vec!["x", "y"]]);
    }

    #[test]
    fn track_from_tag_or_file_name() {
        let song = |file: &str, track| Song {
            id: Uuid::nil(),
            file: file.into(),
            format: String::new(),
            size: 0,
            tags: Tags { track, ..Default::default() },
            ticked: true,
            there: false,
        };
        assert_eq!(song("03 - Numb.mp3", None).track(), Some(3));
        assert_eq!(song("03 - Numb.mp3", Some(5)).track(), Some(5));
        assert_eq!(song("Numb.mp3", None).track(), None);
        assert_eq!(song("03 - Numb.mp3", None).title(), "03 - Numb");
    }
}
