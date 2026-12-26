//! Artists (MusicBrainz search/add), album monitoring and the library scanner.
use anyhow::Context;
use askama::Template;
use axum::{
    Form, Router,
    extract::{Path, Query, State},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    AppError, AppState,
    auth::User,
    external,
    metadata::{self, acoustid, musicbrainz as mb, skyhook},
    profiles::{Choices, Picked},
    render,
};

/// SQL: the normalized names (`key`) each added artist (`id`) goes by: its name, sort name and aliases.
macro_rules! artist_keys {
    () => {
        "SELECT id, norm_name(name) AS key FROM artists
         UNION SELECT id, norm_name(n) FROM artists, unnest(aliases || sort_name) n WHERE norm_name(n) <> ''"
    };
}

/// SQL, added to `norm_name(a) = norm_name(b)`: names of only symbols ("÷", "+") all normalize to nothing, so those are compared as written,
/// except that typographic punctuation equals its plain form ("…" and "..."), as in `torznab::plain_symbols`, and that spaces
/// don't count ("( )" and "()"): `translate` deletes them, as the last character of its first list has no counterpart.
macro_rules! same_symbols {
    ($a:literal, $b:literal) => {
        concat!("(norm_name(", $a, ") <> '' OR ", same_symbols!($a), " = ", same_symbols!($b), ")")
    };
    ($name:literal) => {
        concat!("translate(replace(lower(", $name, "), '…', '...'), '‐‑‒–—―−‘’“” ', '-------''''\"\"')")
    };
}

/// Compile-time SQL (sqlx rejects `format!`ed strings); used through `concat!`.
// Unmatched files whose credited artists (whole tag or any `credit_names` part) are all not added yet,
// grouped per single credited name; ignored names are left out.
// shortcut: a comma in a band name ("Earth, Wind & Fire") splits it; add such a band by search once and its files match.
macro_rules! suggestions_sql {
    () => {
        concat!(
            "SELECT min(c) AS name, count(DISTINCT f.id) FROM files f
     CROSS JOIN LATERAL credit_names(coalesce(f.album_artist, f.artist)) c
     WHERE f.release_group_id IS NULL
       AND norm_name(coalesce(f.album_artist, f.artist)) NOT IN (SELECT key FROM (",
            artist_keys!(),
            ") k)
       AND NOT EXISTS (SELECT 1 FROM credit_names(coalesce(f.album_artist, f.artist)) x
                       WHERE norm_name(x) IN (SELECT key FROM (",
            artist_keys!(),
            ") k))
       AND norm_name(c) NOT IN (SELECT key FROM ignored_artist_names)
     GROUP BY norm_name(c) ORDER BY count(DISTINCT f.id) DESC, name"
        )
    };
}

pub(crate) const AUDIO: &[&str] = &["flac", "mp3", "m4a", "ogg", "opus", "wav", "wv", "ape", "aiff", "aif"];

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/artists", get(artists).post(add_artist))
        .route("/artists/suggest", get(suggest_artists))
        .route("/artists/refresh", post(refresh_all))
        .route("/artists/refresh/progress", get(refresh_progress))
        .route("/artists/selected/refresh", post(refresh_selected))
        .route("/artists/selected/monitor", post(monitor_selected))
        .route("/artists/{id}", get(artist))
        .route("/artists/{id}/refresh", post(refresh_artist))
        .route("/artists/{id}/delete", post(delete_artist))
        .route("/artists/{id}/monitor", post(monitor_artist))
        .route("/albums/{id}/delete", post(delete_album))
        .route("/files/{id}/delete", post(delete_song))
        .route("/artists/photo/{mbid}", get(artist_image))
        .route("/artists/{id}/photos", get(photo_modal))
        .route("/artists/{id}/photos/list", get(photo_list))
        .route("/artists/{id}/photo", post(set_photo).layer(axum::extract::DefaultBodyLimit::max(MAX_COVER + 64 * 1024)))
        .route("/covers/{mbid}", get(album_cover))
        .route("/albums/{id}", get(album))
        .route("/albums/{id}/monitor", post(toggle_monitor))
        .route("/albums/{id}/covers", get(cover_modal))
        .route("/albums/{id}/covers/list", get(cover_list))
        .route("/albums/{id}/cover", post(set_cover).layer(axum::extract::DefaultBodyLimit::max(MAX_COVER + 64 * 1024)))
        .route("/albums/{id}/search", get(search_modal))
        .route("/albums/{id}/find", post(find_album))
        .route("/albums/{id}/search/results", get(interactive_search))
        .route("/albums/{id}/search/source", get(search_source))
        .route("/albums/grab", post(grab))
        .route("/albums/add", post(add_album))
        .route("/artists/bulk", post(bulk_add))
        .route("/library", get(library).post(scan_library))
        .route("/library/scan", get(scan_status))
        .route("/library/suggestions", get(suggestions))
        .route("/library/preview", get(preview).post(save_template))
        .route("/library/apply", post(apply))
        .route("/library/review", get(review))
        .route("/library/review/albums", get(review_albums))
        .route("/library/review/artists", get(review_artists).post(review_add_artist))
        .route("/library/review/{id}", post(decide))
}

#[derive(sqlx::FromRow)]
struct ArtistRow {
    id: i64,
    mbid: String,
    name: String,
    disambiguation: String,
    albums: i64,
    monitored: i64,
    /// Monitored, released albums without files.
    missing: i64,
    /// Labels.
    tags: Vec<String>,
}

impl ArtistRow {
    /// The filter chips this artist falls under, for `list_filter.html`.
    fn cats(&self) -> &'static str {
        match (self.monitored > 0, self.missing > 0) {
            (true, true) => "monitored|missing",
            (true, false) => "monitored",
            (false, _) => "unmonitored",
        }
    }
}

/// A filter chip of `list_filter.html`: key, label, number of rows.
type Chip = (&'static str, &'static str, usize);

/// Counts the rows under each chip; `cats` has each row's "|"-separated keys.
fn chips<'a>(kinds: &[(&'static str, &'static str)], cats: impl Iterator<Item = &'a str> + Clone) -> Vec<Chip> {
    kinds.iter().map(|&(key, label)| (key, label, cats.clone().filter(|c| c.split('|').any(|k| k == key)).count())).collect()
}

#[derive(Template)]
#[template(path = "artists.html")]
struct ArtistsPage {
    user: Option<User>,
    q: String,
    artists: Vec<ArtistRow>,
    chips: Vec<Chip>,
    /// Labels of `tags`, for the filter's dropdown.
    types: Vec<String>,
    /// Every tag, none ticked, for the selected artists' Tags dialog.
    tags: Vec<(i64, String, bool)>,
    results: Vec<mb::Artist>,
    albums: Vec<mb::AlbumHit>,
    album_search: bool,
    error: Option<String>,
    source: &'static str,
    profiles: Choices,
}

impl ArtistsPage {
    fn added(&self, mbid: &str) -> Option<&ArtistRow> {
        self.artists.iter().find(|a| a.mbid == mbid)
    }
}

#[derive(Template)]
#[template(path = "artists_suggest.html")]
struct ArtistsSuggest {
    q: String,
    source: &'static str,
    artists: Vec<(i64, String)>,
    albums: Vec<external::Album>,
}

/// Dropdown under the search box in the top bar: library matches first, then links to search MusicBrainz.
async fn suggest_artists(_: User, State(s): State<AppState>, Query(sq): Query<SearchQuery>) -> Result<Response, AppError> {
    let q = sq.q.trim().to_owned();
    let (mut artists, mut albums) = (Vec::new(), Vec::new());
    if !q.is_empty() {
        artists = sqlx::query_as("SELECT id, name FROM artists WHERE name ILIKE '%' || $1 || '%' ORDER BY name ILIKE $1 || '%' DESC, sort_name LIMIT 5")
            .bind(q.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"))
            .fetch_all(&s.db)
            .await?;
        albums = external::every_album(&s.db).await?;
        // The search also matches artist names: albums with the words in their title come first.
        let title = q.to_lowercase();
        albums.sort_by_key(|a| !a.title.to_lowercase().contains(&title));
        albums = external::search(&q, albums);
        albums.truncate(5);
    }
    render(ArtistsSuggest { q, artists, albums, source: metadata::source_name(&s.db).await? })
}

#[derive(Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: String,
    /// "album" searches album titles instead of artist names.
    #[serde(default)]
    kind: String,
}

async fn artists(user: User, State(s): State<AppState>, Query(sq): Query<SearchQuery>) -> Result<Response, AppError> {
    // Missing: same rule as `AlbumRow::missing`.
    let artists: Vec<ArtistRow> = sqlx::query_as(
        "SELECT a.id, a.mbid::text AS mbid, a.name, a.disambiguation, count(r.id) AS albums, count(r.id) FILTER (WHERE r.monitored) AS monitored,
                count(r.id) FILTER (WHERE r.monitored AND r.first_release_date <> '' AND r.first_release_date <= to_char(now(), 'YYYY-MM-DD')
                    AND NOT EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id)) AS missing,
                ARRAY(SELECT t.label FROM tags t JOIN artist_tags x ON x.tag_id = t.id WHERE x.artist_id = a.id ORDER BY t.label) AS tags
         FROM artists a LEFT JOIN release_groups r ON r.artist_id = a.id
         GROUP BY a.id ORDER BY a.sort_name",
    )
    .fetch_all(&s.db)
    .await?;
    let q = sq.q.trim().to_owned();
    let album_search = sq.kind == "album";
    let (mut results, mut albums, mut error) = (Vec::new(), Vec::new(), None);
    if !q.is_empty() {
        let found = if album_search {
            metadata::search_albums(&s.db, &q).await.map(|r| albums = r)
        } else {
            metadata::search_artists(&s.db, &q).await.map(|r| results = r)
        };
        if let Err(e) = found {
            error = Some(format!("{e:#}"));
        }
    }
    let chips = chips(&[("monitored", "Monitored"), ("unmonitored", "Not monitored"), ("missing", "Missing albums")], artists.iter().map(ArtistRow::cats));
    let tags = crate::tags::choices(&s.db, &[]).await?;
    render(ArtistsPage {
        user: Some(user),
        q,
        artists,
        chips,
        types: tags.iter().map(|t| t.1.clone()).collect(),
        tags,
        results,
        albums,
        album_search,
        error,
        source: metadata::source_name(&s.db).await?,
        profiles: Choices::load(&s.db).await?,
    })
}

#[derive(Deserialize)]
struct AddForm {
    mbid: Uuid,
    #[serde(default)]
    monitor: String,
    /// "true" or "false"; empty, like an empty `monitor`, takes the root folder's.
    #[serde(default)]
    monitor_new: String,
    #[serde(flatten)]
    profiles: Picked,
}

/// Name and albums come from MusicBrainz, not the form.
/// Artist photo, fetched once and kept in `images`; 404 so the `<img>` hides itself.
async fn artist_image(_: User, headers: axum::http::HeaderMap, State(s): State<AppState>, Path(mbid): Path<Uuid>) -> Result<Response, AppError> {
    cached_image(&headers, detached(async move { load_photo(&s.db, &mbid).await }).await?)
}

async fn album_cover(_: User, headers: axum::http::HeaderMap, State(s): State<AppState>, Path(mbid): Path<Uuid>) -> Result<Response, AppError> {
    cached_image(&headers, detached(async move { load_cover(&s.db, &mbid).await }).await?)
}

/// Runs to the end even if the caller goes away, so a download still gets cached when the browser leaves the page.
pub(crate) async fn detached<T: Send + 'static>(work: impl Future<Output = anyhow::Result<T>> + Send + 'static) -> anyhow::Result<T> {
    tokio::spawn(work).await?
}

pub(crate) async fn load_photo(db: &PgPool, mbid: &Uuid) -> anyhow::Result<Option<Vec<u8>>> {
    load_image(db, format!("artist:{mbid}"), async {
        let url = if metadata::use_skyhook(db).await? { skyhook::artist(mbid).await?.0.image } else { mb::artist_image(mbid, 500).await? };
        Ok(match url {
            Some(url) => mb::download(&url).await?,
            None => None,
        })
    })
    .await
}

pub(crate) async fn load_cover(db: &PgPool, mbid: &Uuid) -> anyhow::Result<Option<Vec<u8>>> {
    let url = format!("https://coverartarchive.org/release-group/{mbid}/front-500");
    load_image(db, format!("cover:{mbid}"), mb::download(&url)).await
}

/// The image kept in `images` under `key`, fetched the first time; `None` when the source has none.
async fn load_image(db: &PgPool, key: String, fetch: impl Future<Output = anyhow::Result<Option<(Vec<u8>, String)>>>) -> anyhow::Result<Option<Vec<u8>>> {
    let q = "SELECT data FROM images WHERE key = $1";
    if let Some(data) = sqlx::query_scalar(q).bind(&key).fetch_optional(db).await? {
        return Ok(data);
    }
    // Network errors are not cached, so the next try fetches again.
    let (data, ct) = fetch.await?.map_or((None, String::new()), |(d, c)| (Some(d), c));
    sqlx::query("INSERT INTO images (key, data, content_type) VALUES ($1, $2, $3) ON CONFLICT (key) DO NOTHING")
        .bind(&key)
        .bind(data)
        .bind(ct)
        .execute(db)
        .await?;
    // Read back: an image the user picked during the fetch wins.
    Ok(sqlx::query_scalar(q).bind(&key).fetch_one(db).await?)
}

pub(crate) fn cached_image(headers: &axum::http::HeaderMap, data: Option<Vec<u8>>) -> Result<Response, AppError> {
    use axum::http::{StatusCode, header};
    let Some(d) = data else { return Ok(StatusCode::NOT_FOUND.into_response()) };
    // Revalidated on every view (a picked cover must show at once); unchanged images answer 304 without a body.
    let etag = format!("\"{:x}\"", {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        d.hash(&mut h);
        h.finish()
    });
    if headers.get(header::IF_NONE_MATCH).is_some_and(|v| v.as_bytes() == etag.as_bytes()) {
        return Ok(StatusCode::NOT_MODIFIED.into_response());
    }
    // The stored type came from a remote server; serve only what the bytes prove, so HTML can't run on our origin.
    let ct = image_type(&d).unwrap_or("application/octet-stream");
    Ok(([(header::CONTENT_TYPE, ct.to_owned()), (header::CACHE_CONTROL, "no-cache".into()), (header::ETAG, etag)], d).into_response())
}

/// Largest uploaded cover accepted.
const MAX_COVER: usize = 10 * 1024 * 1024;

/// The image's real type from its first bytes, so a renamed file can't pass as a cover.
fn image_type(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else {
        None
    }
}

#[derive(Template)]
#[template(path = "album_covers.html")]
struct CoverModal {
    id: i64,
    folders: usize,
}

#[derive(Template)]
#[template(path = "album_covers_list.html")]
struct CoverList {
    releases: Vec<mb::CoverRelease>,
    error: bool,
}

/// Folders holding the album's files.
async fn album_dirs(db: &PgPool, id: i64) -> Result<Vec<std::path::PathBuf>, sqlx::Error> {
    let paths: Vec<String> =
        sqlx::query_scalar("SELECT path FROM files WHERE coalesce(manual_release_group_id, release_group_id) = $1").bind(id).fetch_all(db).await?;
    let mut dirs: Vec<std::path::PathBuf> = paths.iter().filter_map(|p| std::path::Path::new(p).parent().map(Into::into)).collect();
    dirs.sort();
    dirs.dedup();
    Ok(dirs)
}

async fn cover_modal(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    render(CoverModal { id, folders: album_dirs(&s.db, id).await?.len() })
}

async fn cover_list(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let (mbid, custom): (String, bool) = sqlx::query_as("SELECT mbid::text, custom FROM release_groups WHERE id = $1").bind(id).fetch_one(&s.db).await?;
    if custom {
        return render(CoverList { releases: Vec::new(), error: false });
    }
    match mb::cover_releases(&mbid).await {
        Ok(releases) => render(CoverList { releases, error: false }),
        Err(e) => {
            tracing::warn!("listing covers: {e:#}");
            render(CoverList { releases: Vec::new(), error: true })
        }
    }
}

/// The cover/photo form: a picked `choice` (release id or candidate index), an uploaded `file`, and `write`.
struct ImageForm {
    choice: Option<String>,
    file: Option<Vec<u8>>,
    write: bool,
}

async fn read_image_form(mut form: axum::extract::Multipart) -> Result<ImageForm, AppError> {
    let mut f = ImageForm { choice: None, file: None, write: false };
    while let Some(field) = form.next_field().await? {
        match field.name() {
            Some("choice") => f.choice = Some(field.text().await?).filter(|c| !c.is_empty()),
            Some("file") => f.file = Some(field.bytes().await?.to_vec()).filter(|b| !b.is_empty()),
            Some("write") => f.write = true,
            _ => {}
        }
    }
    Ok(f)
}

/// An error shown inside the modal: 200 so htmx swaps it in (it ignores 4xx bodies); the text is fixed, never user input.
pub(crate) fn image_error(m: &str) -> Response {
    axum::response::Html(format!(r#"<div class="notification is-danger mt-4">{m}</div>"#)).into_response()
}

/// Checks the image and keeps it as the manual image under `key`; `Err` is the message to show.
async fn save_manual(db: &PgPool, key: String, data: &[u8]) -> anyhow::Result<Result<&'static str, &'static str>> {
    if data.len() > MAX_COVER {
        return Ok(Err("The image is larger than 10 MB."));
    }
    let Some(ct) = image_type(data) else { return Ok(Err("Only JPEG and PNG images can be used.")) };
    sqlx::query(
        "INSERT INTO images (key, data, content_type, manual) VALUES ($1, $2, $3, true)
         ON CONFLICT (key) DO UPDATE SET data = $2, content_type = $3, manual = true",
    )
    .bind(key)
    .bind(data)
    .bind(ct)
    .execute(db)
    .await?;
    Ok(Ok(ct))
}

/// Writes `<stem>.jpg`/`.png` into each folder, removing any `<stem>.*` image first so a hardlinked torrent copy is left alone.
fn replace_image(dirs: &[std::path::PathBuf], stem: &str, ct: &str, data: &[u8]) -> anyhow::Result<()> {
    let name = format!("{stem}.{}", if ct == "image/png" { "png" } else { "jpg" });
    for d in dirs {
        for ext in ["jpg", "jpeg", "png"] {
            let old = d.join(format!("{stem}.{ext}"));
            match std::fs::remove_file(&old) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).with_context(|| format!("removing {}", old.display()))?,
                _ => {}
            }
        }
        std::fs::write(d.join(&name), data).with_context(|| format!("writing {}", d.join(&name).display()))?;
    }
    Ok(())
}

/// "on" replaces album and artist images in the library with Zuppa's own; otherwise only missing ones are written.
pub(crate) const OVERRIDE_IMAGES: &str = "library.override_images";

/// Folders that get an image, from (path, album, artist) per matched file: `(folder, false)` holds one
/// album's files, `(folder, true)` is a top-level folder with one artist's album folders. The library root
/// and folders shared by several albums or artists are left out: no single image fits them.
fn image_dirs(root: &std::path::Path, files: &[(String, Uuid, Uuid)]) -> Vec<(std::path::PathBuf, bool, Uuid)> {
    let mut dirs: std::collections::BTreeMap<(std::path::PathBuf, bool), Option<Uuid>> = Default::default();
    let mut add = |dir, is_artist, id| {
        dirs.entry((dir, is_artist)).and_modify(|e| *e = e.filter(|&x| x == id)).or_insert(Some(id));
    };
    for (path, album, artist) in files {
        let Some(dir) = std::path::Path::new(path).parent() else { continue };
        let Ok(rel) = dir.strip_prefix(root) else { continue };
        let mut parts = rel.components();
        let Some(top) = parts.next() else { continue };
        add(dir.to_path_buf(), false, *album);
        if parts.next().is_some() {
            add(root.join(top), true, *artist);
        }
    }
    dirs.into_iter().filter_map(|((d, is_artist), id)| Some((d, is_artist, id?))).collect()
}

/// The folder already has an image (jpg, jpeg or png) with one of these names.
fn has_image(dir: &std::path::Path, stems: &[&str]) -> std::io::Result<bool> {
    for e in std::fs::read_dir(dir)? {
        let n = e?.file_name().to_string_lossy().to_lowercase();
        let (stem, ext) = n.rsplit_once('.').unwrap_or((&n, ""));
        if stems.contains(&stem) && ["jpg", "jpeg", "png"].contains(&ext) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// In the background, writes `cover` and `artist` images into the folders of surely matched files.
/// Runs at startup, after each library scan (so after imports too) and when overriding is switched on.
pub(crate) fn write_images(db: PgPool) {
    // Runs wait for each other, so files found during a long run are not missed.
    static RUNNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    tokio::spawn(async move {
        let _running = RUNNING.lock().await;
        match write_all_images(&db).await {
            Ok(0) => {}
            Ok(n) => {
                tracing::info!("wrote {n} album and artist images to the library");
                crate::notify::library_changed(&db);
            }
            Err(e) => tracing::warn!("writing library images: {e:#}"),
        }
    });
}

async fn write_all_images(db: &PgPool) -> anyhow::Result<usize> {
    let files: Vec<(String, Uuid, Uuid)> = sqlx::query_as(
        "SELECT f.path, r.mbid, a.mbid FROM files f
         JOIN release_groups r ON r.id = coalesce(f.manual_release_group_id, f.release_group_id)
         JOIN artists a ON a.id = r.artist_id
         WHERE f.manual_release_group_id IS NOT NULL OR f.match_confidence >= $1",
    )
    .bind(review_below(db).await?)
    .fetch_all(db)
    .await?;
    let mut written = 0;
    let roots = root_paths(db).await?;
    for (dir, is_artist, id) in roots.iter().flat_map(|root| image_dirs(root.as_ref(), &files)) {
        // One failing image must not stop the rest; it is retried after the next scan.
        match write_image(db, &dir, is_artist, &id).await {
            Ok(w) => written += usize::from(w),
            Err(e) => tracing::warn!("image for {}: {e:#}", dir.display()),
        }
    }
    Ok(written)
}

/// Writes the folder's image if it has none, or if overriding is on and it differs. True if written.
async fn write_image(db: &PgPool, dir: &std::path::Path, is_artist: bool, id: &Uuid) -> anyhow::Result<bool> {
    let (stem, stems): (_, &[&str]) = if is_artist { ("artist", &["artist"]) } else { ("cover", &["cover", "folder", "front"]) };
    // Read per folder, so switching it off stops a run in progress.
    let keep = async || anyhow::Ok(setting(db, OVERRIDE_IMAGES).await?.as_deref() != Some("on") && has_image(dir, stems)?);
    if keep().await? {
        return Ok(false);
    }
    let data = if is_artist { load_photo(db, id).await? } else { load_cover(db, id).await? };
    let Some(data) = data else { return Ok(false) };
    let Some(ct) = image_type(&data) else { return Ok(false) };
    let file = dir.join(format!("{stem}.{}", if ct == "image/png" { "png" } else { "jpg" }));
    // Checked again: the fetch can take a while and the user may have added an image meanwhile.
    if std::fs::read(&file).is_ok_and(|old| old == data) || keep().await? {
        return Ok(false);
    }
    replace_image(&[dir.to_path_buf()], stem, ct, &data)?;
    Ok(true)
}

fn release_cover(release: impl std::fmt::Display) -> String {
    format!("https://coverartarchive.org/release/{release}/front-500")
}

/// Sets the album cover from a picked release (`choice`) or an uploaded `file`; with `write`, also replaces
/// `cover.jpg`/`.png` in the album folders.
async fn set_cover(_: User, State(s): State<AppState>, Path(id): Path<i64>, form: axum::extract::Multipart) -> Result<Response, AppError> {
    let f = read_image_form(form).await?;
    let data = match (f.file, f.choice) {
        (Some(d), _) => d,
        (None, Some(r)) => {
            let Ok(r) = r.parse::<Uuid>() else { return Ok(image_error("Unknown release.")) };
            match mb::download(&release_cover(r)).await? {
                Some((d, _)) => d,
                None => return Ok(image_error("That release has no front cover.")),
            }
        }
        (None, None) => return Ok(image_error("Pick a cover or choose a file.")),
    };
    let mbid: Uuid = sqlx::query_scalar("SELECT mbid FROM release_groups WHERE id = $1").bind(id).fetch_one(&s.db).await?;
    let ct = match save_manual(&s.db, format!("cover:{mbid}"), &data).await? {
        Ok(ct) => ct,
        Err(m) => return Ok(image_error(m)),
    };
    if f.write {
        replace_image(&album_dirs(&s.db, id).await?, "cover", ct, &data)?;
        crate::notify::library_changed(&s.db);
    }
    Ok(([("HX-Redirect", format!("/albums/{id}"))], "").into_response())
}

/// Photos offered for an artist: every SkyHook image plus the Wikidata/Commons photo, each best effort.
async fn photo_candidates(mbid: &Uuid) -> Vec<(String, String)> {
    let mut out = skyhook::artist_images(mbid).await.unwrap_or_else(|e| {
        tracing::warn!("listing artist images: {e:#}");
        Vec::new()
    });
    match mb::artist_image(mbid, 500).await {
        Ok(Some(url)) => out.push(("Wikimedia Commons".into(), url)),
        Ok(None) => {}
        Err(e) => tracing::warn!("listing artist images: {e:#}"),
    }
    out
}

/// Artist folders: the folders holding its album folders, never a root folder itself.
async fn artist_dirs(db: &PgPool, id: i64) -> Result<Vec<std::path::PathBuf>, sqlx::Error> {
    let roots = root_paths(db).await?;
    let albums: Vec<i64> = sqlx::query_scalar("SELECT id FROM release_groups WHERE artist_id = $1").bind(id).fetch_all(db).await?;
    let mut dirs = Vec::new();
    for a in albums {
        dirs.extend(album_dirs(db, a).await?.into_iter().filter_map(|d| d.parent().map(std::path::Path::to_path_buf)));
    }
    dirs.retain(|d| roots.iter().map(std::path::Path::new).any(|root| d.starts_with(root) && d != root));
    dirs.sort();
    dirs.dedup();
    Ok(dirs)
}

#[derive(Template)]
#[template(path = "artist_photos.html")]
struct PhotoModal {
    id: i64,
    folders: usize,
}

#[derive(Template)]
#[template(path = "artist_photos_list.html")]
struct PhotoList {
    photos: Vec<(String, String)>,
}

async fn photo_modal(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    render(PhotoModal { id, folders: artist_dirs(&s.db, id).await?.len() })
}

async fn photo_list(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let (mbid, custom): (Uuid, bool) = sqlx::query_as("SELECT mbid, custom FROM artists WHERE id = $1").bind(id).fetch_one(&s.db).await?;
    render(PhotoList { photos: if custom { Vec::new() } else { photo_candidates(&mbid).await } })
}

/// Sets the artist photo from a candidate (`choice` = its index, so only URLs we listed get fetched) or an
/// uploaded `file`; with `write`, also replaces `artist.jpg`/`.png` in the artist folders.
async fn set_photo(_: User, State(s): State<AppState>, Path(id): Path<i64>, form: axum::extract::Multipart) -> Result<Response, AppError> {
    let f = read_image_form(form).await?;
    let mbid: Uuid = sqlx::query_scalar("SELECT mbid FROM artists WHERE id = $1").bind(id).fetch_one(&s.db).await?;
    let data = match (f.file, f.choice) {
        (Some(d), _) => d,
        (None, Some(c)) => {
            let url = match c.parse::<usize>() {
                Ok(i) => photo_candidates(&mbid).await.into_iter().nth(i).map(|(_, u)| u),
                Err(_) => None,
            };
            let Some(url) = url else { return Ok(image_error("That photo is no longer available.")) };
            match mb::download(&url).await? {
                Some((d, _)) => d,
                None => return Ok(image_error("That photo is no longer available.")),
            }
        }
        (None, None) => return Ok(image_error("Pick a photo or choose a file.")),
    };
    let ct = match save_manual(&s.db, format!("artist:{mbid}"), &data).await? {
        Ok(ct) => ct,
        Err(m) => return Ok(image_error(m)),
    };
    if f.write {
        replace_image(&artist_dirs(&s.db, id).await?, "artist", ct, &data)?;
        crate::notify::library_changed(&s.db);
    }
    Ok(([("HX-Redirect", format!("/artists/{id}"))], "").into_response())
}

/// The id the images of an album or artist are found by. Custom ones have none: their id is made up.
fn official(row: Option<(Uuid, bool)>, what: &str) -> anyhow::Result<Uuid> {
    match row {
        Some((mbid, false)) => Ok(mbid),
        Some(_) => anyhow::bail!("This {what} was added by hand, so there are no images to pick from. The user can upload one on its page."),
        None => anyhow::bail!("No {what} has this {what}_id"),
    }
}

async fn official_album(db: &PgPool, id: i64) -> anyhow::Result<Uuid> {
    official(sqlx::query_as("SELECT mbid, custom FROM release_groups WHERE id = $1").bind(id).fetch_optional(db).await?, "album")
}

async fn official_artist(db: &PgPool, id: i64) -> anyhow::Result<Uuid> {
    official(sqlx::query_as("SELECT mbid, custom FROM artists WHERE id = $1").bind(id).fetch_optional(db).await?, "artist")
}

/// Covers an album can get, for MCP.
pub(crate) async fn covers_overview(db: &PgPool, id: i64) -> anyhow::Result<serde_json::Value> {
    let covers = mb::cover_releases(&official_album(db, id).await?.to_string()).await?;
    Ok(covers
        .iter()
        .map(|c| serde_json::json!({ "cover_id": c.id, "title": c.title, "release_date": c.date, "country": c.country, "url": release_cover(&c.id) }))
        .collect())
}

/// Sets one of the covers `covers_overview` lists, in Zuppa only: replacing files in the album folders takes the web page.
pub(crate) async fn pick_cover(db: &PgPool, id: i64, cover: Uuid) -> anyhow::Result<()> {
    let mbid = official_album(db, id).await?;
    let listed = mb::cover_releases(&mbid.to_string()).await?.iter().any(|c| c.id.parse() == Ok(cover));
    anyhow::ensure!(listed, "This album has no cover with this cover_id; list its covers again");
    keep_image(db, format!("cover:{mbid}"), &release_cover(cover)).await
}

/// Photos an artist can get, for MCP.
pub(crate) async fn photos_overview(db: &PgPool, id: i64) -> anyhow::Result<serde_json::Value> {
    let photos = photo_candidates(&official_artist(db, id).await?).await;
    Ok(photos.iter().map(|(kind, url)| serde_json::json!({ "kind": kind, "url": url })).collect())
}

/// Sets one of the photos `photos_overview` lists, in Zuppa only. Any other URL is refused, so the server never fetches it.
pub(crate) async fn pick_photo(db: &PgPool, id: i64, url: &str) -> anyhow::Result<()> {
    let mbid = official_artist(db, id).await?;
    let listed = photo_candidates(&mbid).await.iter().any(|(_, u)| u == url);
    anyhow::ensure!(listed, "This artist has no photo with this url; list its photos again");
    keep_image(db, format!("artist:{mbid}"), url).await
}

async fn keep_image(db: &PgPool, key: String, url: &str) -> anyhow::Result<()> {
    let (data, _) = mb::download(url).await?.context("That image is no longer available")?;
    save_manual(db, key, &data).await?.map(|_| ()).map_err(anyhow::Error::msg)
}

async fn add_artist(_: User, State(s): State<AppState>, Form(f): Form<AddForm>) -> Result<Response, AppError> {
    let id = add_from_dialog(&s.db, &f).await?;
    Ok(Redirect::to(&format!("/artists/{id}")).into_response())
}

/// Adds the artist unmonitored first, as only then its root folder is known.
async fn add_from_dialog(db: &PgPool, f: &AddForm) -> anyhow::Result<i64> {
    let (id, new) = add_official_artist(db, f.mbid, "none", false, &f.profiles).await?;
    if new {
        monitor_as_picked(db, id, f).await?;
    }
    Ok(id)
}

/// Monitors a new artist as picked in the add dialog; what wasn't picked comes from the root folder it is in.
async fn monitor_as_picked(db: &PgPool, artist: i64, f: &AddForm) -> anyhow::Result<()> {
    let (option, new): (String, bool) = sqlx::query_as(
        "SELECT coalesce(nullif($2, ''), r.monitor), coalesce($3, r.monitor_new) FROM artists a JOIN root_folders r ON r.id = a.root_folder_id WHERE a.id = $1",
    )
    .bind(artist)
    .bind(&f.monitor)
    .bind(f.monitor_new.parse::<bool>().ok())
    .fetch_one(db)
    .await?;
    set_monitoring(db, artist, &option, new, &f.profiles).await
}

/// Adds an artist from the metadata source; true if it wasn't there yet.
pub(crate) async fn add_official_artist(db: &PgPool, mbid: Uuid, monitor: &str, monitor_new: bool, profiles: &Picked) -> anyhow::Result<(i64, bool)> {
    let (id, new) = insert_artist(db, mbid).await?;
    match_files(db).await?;
    // Re-adding an artist already there keeps the monitoring chosen before.
    if new {
        settle_new_artist(db, id, profiles.root()).await?;
        set_monitoring(db, id, monitor, monitor_new, profiles).await?;
    }
    Ok((id, new))
}

#[derive(Deserialize)]
struct AddAlbumForm {
    mbid: Uuid,
    artist: Uuid,
    #[serde(default)]
    monitor_new: String,
}

/// Adds the album's artist (if needed) and monitors just that album.
async fn add_album(_: User, State(s): State<AppState>, Form(f): Form<AddAlbumForm>) -> Result<Response, AppError> {
    let (artist, album) = add_official_album(&s.db, f.artist, f.mbid, f.monitor_new == "true").await?;
    // The album search and the artist's album list can disagree (e.g. a group credited to another artist): fall back to the artist.
    Ok(Redirect::to(&album.map_or(format!("/artists/{artist}"), |id| format!("/albums/{id}"))).into_response())
}

/// Monitors an album from the metadata source, adding its artist first if needed. No album id: the artist's list lacks it.
pub(crate) async fn add_official_album(db: &PgPool, artist: Uuid, mbid: Uuid, monitor_new: bool) -> anyhow::Result<(i64, Option<i64>)> {
    let (artist, new) = insert_artist(db, artist).await?;
    if new && monitor_new {
        sqlx::query("UPDATE artists SET monitor_new = true WHERE id = $1").bind(artist).execute(db).await?;
    }
    let album: Option<i64> = sqlx::query_scalar("UPDATE release_groups SET monitored = true WHERE mbid = $1 AND artist_id = $2 RETURNING id")
        .bind(mbid)
        .bind(artist)
        .fetch_optional(db)
        .await?;
    match_files(db).await?;
    Ok((artist, album))
}

/// `settle_root` in a transaction of its own.
pub(crate) async fn settle_new_artist(db: &PgPool, artist: i64, root: Option<i64>) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    settle_root(&mut tx, artist, root).await?;
    tx.commit().await
}

/// Puts a newly added artist in `root`, or in the root folder holding most of its files (the first one when it
/// has none), and gives it its profiles (the default where the folder has none) and tags, instead of those of the folder
/// it was in. Its monitoring is only for the dialogs: an artist found by a scan must not start downloads by itself.
/// Files not matched yet count when their tags name the artist, or when `match_files` would match them to its albums.
async fn settle_root(tx: &mut sqlx::PgConnection, artist: i64, root: Option<i64>) -> sqlx::Result<()> {
    sqlx::query(
        "DELETE FROM artist_tags t USING artists a, root_folder_tags d
         WHERE a.id = $1 AND t.artist_id = a.id AND d.root_folder_id = a.root_folder_id AND d.tag_id = t.tag_id",
    )
    .bind(artist)
    .execute(&mut *tx)
    .await?;
    sqlx::query(concat!(
        "WITH names AS (SELECT norm_name(n) AS name FROM artists, unnest(aliases || name || sort_name) n WHERE id = $1 AND norm_name(n) <> ''),
              albums AS (SELECT mbid::text AS mbid, norm_name(title) AS title FROM release_groups WHERE artist_id = $1)
         UPDATE artists a SET root_folder_id = coalesce((SELECT id FROM root_folders WHERE id = $2),
             (SELECT root_folder_of(f.path) FROM files f LEFT JOIN release_groups r ON r.id = f.release_group_id
              CROSS JOIN LATERAL (SELECT coalesce(f.album_artist, f.artist) AS artist) t
              WHERE r.artist_id = $1 OR (r.id IS NULL AND (
                  f.mb_artist_id = (SELECT mbid FROM artists WHERE id = $1)
                  OR (norm_name(t.artist) = norm_name(a.name) AND ",
        same_symbols!("t.artist", "a.name"),
        ")
                  OR lower(f.mb_release_group_id) IN (SELECT mbid FROM albums)
                  OR (f.acoustid_score >= 0.5 AND f.acoustid_release_groups && ARRAY(SELECT mbid FROM albums))
                  OR (norm_name(f.album) IN (SELECT title FROM albums)
                      AND (norm_name(t.artist) IN (SELECT name FROM names)
                           OR EXISTS (SELECT 1 FROM credit_names(t.artist) c WHERE norm_name(c) IN (SELECT name FROM names))))))
              GROUP BY 1 ORDER BY count(*) DESC, 1 LIMIT 1), root_folder_id)
         WHERE id = $1",
    ))
    .bind(artist)
    .bind(root)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE artists a SET quality_profile_id = coalesce(d.quality_profile_id, default_quality_profile()),
                metadata_profile_id = coalesce(d.metadata_profile_id, default_metadata_profile())
         FROM root_folders d WHERE d.id = a.root_folder_id AND a.id = $1",
    )
    .bind(artist)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO artist_tags SELECT a.id, t.tag_id FROM artists a JOIN root_folder_tags t ON t.root_folder_id = a.root_folder_id
         WHERE a.id = $1 ON CONFLICT DO NOTHING",
    )
    .bind(artist)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Adds the artist and its albums unless already added; returns its id and whether it was missing when asked: also true
/// when a scan adds it during the fetch, so that a user's add still applies its choices.
/// The row comes with its root folder, profiles and tags (see `save_artist`); only a user's choice may change them later.
/// Callers run `match_files` afterwards.
pub(crate) async fn insert_artist(db: &PgPool, mbid: Uuid) -> anyhow::Result<(i64, bool)> {
    insert_artist_like(db, mbid, None).await
}

/// `insert_artist`, but one added now takes the root folder and profiles of the artist `like`, and no tags.
pub(crate) async fn insert_artist_like(db: &PgPool, mbid: Uuid, like: Option<i64>) -> anyhow::Result<(i64, bool)> {
    if let Some(id) = sqlx::query_scalar::<_, i64>("SELECT id FROM artists WHERE mbid = $1").bind(mbid).fetch_optional(db).await? {
        return Ok((id, false));
    }
    let (id, ..) = refresh(db, mbid, like).await.map_err(crate::custom::unknown_artist)?;
    tokio::spawn(fill_dates(db.clone(), id));
    Ok((id, true))
}

#[derive(Deserialize)]
struct MonitorForm {
    monitor: String,
    #[serde(default)]
    monitor_new: String,
    #[serde(flatten)]
    profiles: Picked,
}

pub(crate) const TYPES: &[&str] = &["Album", "EP", "Single"];
pub(crate) const SECONDARY_TYPES: &[&str] =
    &["Live", "Compilation", "Soundtrack", "Remix", "DJ-mix", "Demo", "Interview", "Spokenword", "Audiobook", "Mixtape/Street"];
/// SQL: whether album types `$t`/`$s` pass artist `a`'s metadata profile.
/// A macro so queries stay `&'static str` (sqlx refuses runtime-built SQL).
macro_rules! type_ok {
    ($t:literal, $s:literal) => {
        concat!("EXISTS (SELECT 1 FROM metadata_profiles m WHERE m.id = a.metadata_profile_id AND ", $t, " = ANY(m.types) AND NOT ", $s, " && m.exclude)")
    };
}

/// Re-applies a monitoring option to the artist's albums and sets whether new albums come in monitored.
async fn monitor_artist(_: User, State(s): State<AppState>, Path(id): Path<i64>, Form(f): Form<MonitorForm>) -> Result<Response, AppError> {
    set_monitoring(&s.db, id, &f.monitor, f.monitor_new == "true", &f.profiles).await?;
    let to = if f.profiles.moves() { format!("/library/preview?artist={id}&move=true") } else { format!("/artists/{id}") };
    Ok(Redirect::to(&to).into_response())
}

/// Monitors the artist's albums picked by `option` (see `pick_monitored`), unmonitors the rest
/// (an empty or unknown option leaves albums as they are), and sets `monitor_new` and the picked
/// profiles. Albums the metadata profile leaves out are never picked.
pub(crate) async fn set_monitoring(db: &PgPool, artist: i64, option: &str, monitor_new: bool, profiles: &Picked) -> anyhow::Result<()> {
    let mut tx = db.begin().await?;
    apply_monitoring(&mut tx, artist, option, Some(monitor_new), profiles).await?;
    tx.commit().await?;
    Ok(())
}

/// `set_monitoring` inside a transaction; a `monitor_new` of None keeps the saved one too.
async fn apply_monitoring(tx: &mut sqlx::PgConnection, artist: i64, option: &str, monitor_new: Option<bool>, profiles: &Picked) -> anyhow::Result<()> {
    if let Some(new) = monitor_new {
        sqlx::query("UPDATE artists SET monitor_new = $2 WHERE id = $1").bind(artist).bind(new).execute(&mut *tx).await?;
    }
    profiles.save(&mut *tx, artist).await?;
    if MONITOR_OPTIONS.contains(&option) {
        let albums = pickable_albums(&mut *tx, artist).await?;
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        sqlx::query("UPDATE release_groups SET monitored = id = ANY($2) WHERE artist_id = $1")
            .bind(artist)
            .bind(pick_monitored(option, &albums, &today))
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}

/// "3,1,x" → [1, 3]: the ids of the artists selected on the Artists page. Sorted, so that two changes lock rows in the same order.
pub(crate) fn id_list(s: &str) -> Vec<i64> {
    let mut ids: Vec<i64> = s.split(',').filter_map(|i| i.trim().parse().ok()).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

#[derive(Deserialize)]
struct MonitorSelected {
    ids: String,
    monitor: String,
    /// "true" or "false"; empty keeps each artist's.
    monitor_new: String,
    #[serde(flatten)]
    profiles: Picked,
}

/// Changes the monitoring of several artists, all or none.
async fn monitor_selected(_: User, State(s): State<AppState>, Form(f): Form<MonitorSelected>) -> Result<Response, AppError> {
    let mut tx = s.db.begin().await?;
    for id in id_list(&f.ids) {
        apply_monitoring(&mut tx, id, &f.monitor, f.monitor_new.parse().ok(), &f.profiles).await?;
    }
    tx.commit().await?;
    crate::custom::answer(Ok(if f.profiles.moves() { format!("/library/preview?artists={}&move=true", f.ids) } else { "/artists".into() }))
}

pub(crate) const MONITOR_OPTIONS: &[&str] = &["all", "future", "missing", "existing", "first", "latest", "none"];

/// (id, primary type, first release date, has files)
type Album = (i64, String, String, bool);

/// The artist's albums its metadata profile allows: the ones a monitoring option can pick.
async fn pickable_albums(db: impl sqlx::PgExecutor<'_>, artist: i64) -> Result<Vec<Album>, sqlx::Error> {
    sqlx::query_as(concat!(
        "SELECT r.id, r.primary_type, r.first_release_date,
                EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id OR f.manual_release_group_id = r.id)
         FROM release_groups r JOIN artists a ON a.id = r.artist_id
         WHERE r.artist_id = $1 AND ",
        type_ok!("r.primary_type", "r.secondary_types")
    ))
    .bind(artist)
    .fetch_all(db)
    .await
}

/// The first option that picks exactly the `monitored` albums, so applying it changes nothing; "" when none does.
fn current_option(monitored: &[i64], albums: &[Album], today: &str) -> &'static str {
    if monitored.is_empty() {
        return "none";
    }
    let sorted = |mut ids: Vec<i64>| {
        ids.sort_unstable();
        ids
    };
    let monitored = sorted(monitored.to_vec());
    MONITOR_OPTIONS.iter().copied().find(|o| sorted(pick_monitored(o, albums, today)) == monitored).unwrap_or_default()
}

/// Ids of the albums `option` monitors. Dates are MusicBrainz text ("2019", "2019-05", "2019-05-02"),
/// compared as strings against `today` ("YYYY-MM-DD"); a year-only date sorts before full dates of that year.
fn pick_monitored(option: &str, albums: &[Album], today: &str) -> Vec<i64> {
    // First/latest only look at dated albums of type Album; ties go to the lowest id.
    let dated = || albums.iter().filter(|a| a.1 == "Album" && !a.2.is_empty());
    let one = |a: Option<&Album>| a.map(|a| a.0).into_iter().collect();
    match option {
        "first" => one(dated().min_by(|a, b| a.2.cmp(&b.2).then(a.0.cmp(&b.0)))),
        "latest" => one(dated().filter(|a| a.2.as_str() <= today).max_by(|a, b| a.2.cmp(&b.2).then(b.0.cmp(&a.0)))),
        _ => albums
            .iter()
            .filter(|a| match option {
                "all" => true,
                "future" => a.2.is_empty() || a.2.as_str() > today,
                "missing" => !a.3,
                "existing" => a.3,
                _ => false,
            })
            .map(|a| a.0)
            .collect(),
    }
}

/// Every hour, refreshes artists not refreshed for a day, one at a time.
pub fn start_refresh(db: PgPool) {
    tokio::spawn(async move {
        loop {
            if let Err(e) = refresh_due(&db).await {
                tracing::warn!("Artist refresh failed: {e:#}");
            }
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        }
    });
}

/// (artists refreshed, artists to refresh) while a `refresh_due` run is going.
static REFRESH_PROGRESS: std::sync::Mutex<Option<(usize, usize)>> = std::sync::Mutex::new(None);

struct ClearRefresh;

impl Drop for ClearRefresh {
    fn drop(&mut self) {
        *REFRESH_PROGRESS.lock().unwrap() = None;
    }
}

/// One run at a time: the hourly loop and Refresh all would double MusicBrainz's request rate.
static REFRESH_RUNNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Refreshes the artists that are due; does nothing if a run is going.
async fn refresh_due(db: &PgPool) -> anyhow::Result<()> {
    let Ok(_running) = REFRESH_RUNNING.try_lock() else { return Ok(()) };
    refresh_due_locked(db).await
}

/// `refresh_due` for callers that hold `REFRESH_RUNNING`.
async fn refresh_due_locked(db: &PgPool) -> anyhow::Result<()> {
    let due: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT mbid, name FROM artists WHERE NOT custom AND (refreshed_at IS NULL OR refreshed_at < now() - interval '1 day') ORDER BY refreshed_at NULLS FIRST",
    )
    .fetch_all(db)
    .await?;
    if due.is_empty() {
        return Ok(());
    }
    *REFRESH_PROGRESS.lock().unwrap() = Some((0, due.len()));
    let _clear = ClearRefresh;
    let (mut added, mut removed) = (0, 0);
    for (i, (mbid, name)) in due.iter().enumerate() {
        *REFRESH_PROGRESS.lock().unwrap() = Some((i, due.len()));
        match refresh(db, *mbid, None).await {
            Ok((id, a, r)) => {
                (added, removed) = (added + a, removed + r);
                // Inline, not spawned: one artist at a time keeps MusicBrainz's rate limit.
                fill_dates(db.clone(), id).await;
            }
            // One artist failing (source down, artist merged) must not stop the rest.
            Err(e) => tracing::warn!("Could not refresh {name}: {e:#}"),
        }
    }
    if added > 0 {
        match_files(db).await?;
    }
    tracing::info!("Refreshed {} artists: {added} new albums, {removed} removed", due.len());
    Ok(())
}

/// Fetches the artist and its albums and saves them: new albums come in unmonitored, known ones get the
/// source's title, type and date (unless it has none, or just the year or month of the one known), and albums the source dropped go
/// unless they are custom or have files or downloads. Returns (artist id, albums added, albums removed).
/// `like`: see `insert_artist_like`.
pub(crate) async fn refresh(db: &PgPool, mbid: Uuid, like: Option<i64>) -> anyhow::Result<(i64, u64, u64)> {
    let skyhook = metadata::use_skyhook(db).await?;
    let (a, mut groups) = if skyhook { skyhook::artist(&mbid).await? } else { (mb::artist(&mbid).await?, mb::release_groups(&mbid).await?) };

    // New albums that several custom ones could become (self-titled ones): `adopt_custom` needs the year to tell them apart.
    let undated: Vec<&mb::ReleaseGroup> = groups.iter().filter(|g| g.first_release_date.is_empty()).collect();
    let ambiguous: Vec<String> = sqlx::query_scalar(
        "SELECT g.id FROM UNNEST($2::text[], $3::text[], $4::text[]) g(id, title, kind)
         JOIN release_groups r ON r.custom AND r.primary_type = g.kind AND norm_name(r.title) = norm_name(g.title) AND norm_name(g.title) <> ''
         JOIN artists a ON a.id = r.artist_id AND a.mbid = $1
         WHERE NOT EXISTS (SELECT 1 FROM release_groups o WHERE o.mbid::text = g.id)
         GROUP BY g.id HAVING count(*) > 1",
    )
    .bind(mbid)
    .bind(undated.iter().map(|g| g.id.as_str()).collect::<Vec<_>>())
    .bind(undated.iter().map(|g| g.title.as_str()).collect::<Vec<_>>())
    .bind(undated.iter().map(|g| g.primary_type.as_deref().unwrap_or_default()).collect::<Vec<_>>())
    .fetch_all(db)
    .await?;
    for g in groups.iter_mut().filter(|g| ambiguous.contains(&g.id)) {
        g.first_release_date = metadata::release_group_date(db, &Uuid::parse_str(&g.id)?).await?;
    }

    save_artist(db, mbid, a, groups, like).await
}

/// The part of `refresh` after the fetch. An artist that wasn't there gets its root folder in the same transaction:
/// done later, that could replace what a user picked meanwhile.
async fn save_artist(db: &PgPool, mbid: Uuid, a: mb::Artist, groups: Vec<mb::ReleaseGroup>, like: Option<i64>) -> anyhow::Result<(i64, u64, u64)> {
    let mut tx = db.begin().await?;
    // xmax = 0 only on a fresh insert.
    let (id, new): (i64, bool) = sqlx::query_as(
        "INSERT INTO artists (mbid, name, sort_name, disambiguation, aliases, refreshed_at) VALUES ($1, $2, $3, $4, $5, now())
         ON CONFLICT (mbid) DO UPDATE SET name = EXCLUDED.name, sort_name = EXCLUDED.sort_name,
             disambiguation = EXCLUDED.disambiguation, aliases = EXCLUDED.aliases, refreshed_at = now()
         RETURNING id, xmax = 0",
    )
    .bind(mbid)
    .bind(&a.name)
    .bind(&a.sort_name)
    .bind(&a.disambiguation)
    .bind(&a.aliases)
    .fetch_one(&mut *tx)
    .await?;
    let (mut added, mut keep) = (0, Vec::with_capacity(groups.len()));
    for g in groups {
        let gid = Uuid::parse_str(&g.id)?;
        keep.push(gid);
        adopt_custom(&mut tx, id, gid, &g.title, g.primary_type.as_deref().unwrap_or_default(), &g.first_release_date).await?;
        // A group already held by another artist is left alone.
        // A new album comes in monitored when the artist has monitor_new on and its metadata profile allows the album.
        let inserted: Option<bool> = sqlx::query_scalar(concat!(
            "INSERT INTO release_groups (mbid, artist_id, title, primary_type, first_release_date, secondary_types, monitored)
             VALUES ($1, $2, $3, $4, $5, $6, (SELECT a.monitor_new AND ",
            type_ok!("$4", "$6"),
            " FROM artists a WHERE a.id = $2))
             ON CONFLICT (mbid) DO UPDATE SET title = EXCLUDED.title, primary_type = EXCLUDED.primary_type, secondary_types = EXCLUDED.secondary_types,
                 first_release_date = CASE WHEN starts_with(release_groups.first_release_date, EXCLUDED.first_release_date)
                     THEN release_groups.first_release_date ELSE EXCLUDED.first_release_date END
             WHERE release_groups.artist_id = EXCLUDED.artist_id
             RETURNING xmax = 0"
        ))
        .bind(gid)
        .bind(id)
        .bind(&g.title)
        .bind(g.primary_type.unwrap_or_default())
        .bind(&g.first_release_date)
        .bind(&g.secondary_types)
        .fetch_optional(&mut *tx)
        .await?;
        added += u64::from(inserted == Some(true));
    }
    // Deleting a group cascades to its downloads, so keep any with downloads or files.
    let removed = sqlx::query(
        "DELETE FROM release_groups r WHERE r.artist_id = $1 AND NOT r.custom AND r.mbid <> ALL($2)
           AND NOT EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id OR f.manual_release_group_id = r.id)
           AND NOT EXISTS (SELECT 1 FROM downloads d WHERE d.release_group_id = r.id)",
    )
    .bind(id)
    .bind(&keep)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if new {
        settle_root(&mut tx, id, None).await?;
    }
    // Also when a scan added the artist during the fetch.
    if let Some(like) = like {
        sqlx::query(
            "WITH taken AS (
                 UPDATE artists o SET quality_profile_id = c.quality_profile_id, metadata_profile_id = c.metadata_profile_id, root_folder_id = c.root_folder_id
                 FROM artists c WHERE o.id = $1 AND c.id = $2 RETURNING o.id)
             DELETE FROM artist_tags t USING taken WHERE t.artist_id = taken.id",
        )
        .bind(id)
        .bind(like)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok((id, added, removed))
}

/// Turns the artist's custom album of the same type and title into the official album `gid`, unless that one is
/// already here. The row stays, so files, downloads and monitoring do too; `cached_tracklist` replaces the typed songs
/// once the source has a tracklist. Of several (self-titled albums), the one from the official year wins.
async fn adopt_custom(tx: &mut sqlx::PgConnection, artist: i64, gid: Uuid, title: &str, kind: &str, date: &str) -> Result<(), sqlx::Error> {
    let Some((id, old)) = sqlx::query_as::<_, (i64, Uuid)>(
        "SELECT id, mbid FROM release_groups
         WHERE artist_id = $1 AND custom AND primary_type = $4 AND norm_name(title) = norm_name($3) AND norm_name($3) <> ''
           AND NOT EXISTS (SELECT 1 FROM release_groups WHERE mbid = $2)
         ORDER BY left(first_release_date, 4) = left($5, 4) DESC, id LIMIT 1",
    )
    .bind(artist)
    .bind(gid)
    .bind(title)
    .bind(kind)
    .bind(date)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(());
    };
    sqlx::query("UPDATE release_groups SET mbid = $2, custom = false, tracks_fetched = false WHERE id = $1").bind(id).bind(gid).execute(&mut *tx).await?;
    move_image(tx, "cover", old, gid).await?;
    tracing::info!("Custom album {title} is now listed by the metadata source");
    Ok(())
}

/// Moves a custom item's uploaded image to its official ID, over the one there; the "no image" marker goes, so the
/// official one loads. `kind` is "cover" or "artist".
pub(crate) async fn move_image(tx: &mut sqlx::PgConnection, kind: &str, from: Uuid, to: Uuid) -> Result<(), sqlx::Error> {
    let (from, to) = (format!("{kind}:{from}"), format!("{kind}:{to}"));
    sqlx::query("DELETE FROM images WHERE (key = $1 AND NOT manual) OR (key = $2 AND EXISTS (SELECT 1 FROM images WHERE key = $1 AND manual))")
        .bind(&from)
        .bind(&to)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE images SET key = $2 WHERE key = $1").bind(&from).bind(&to).execute(&mut *tx).await?;
    Ok(())
}

/// Artists with a `fill_dates` retry waiting, so refreshes don't stack up more.
static DATE_RETRIES: std::sync::Mutex<Vec<i64>> = std::sync::Mutex::new(Vec::new());

/// SkyHook's artist listing leaves some release dates out; fill them in the background from its album pages.
/// On an error it logs and tries the artist again later, backing off from 5 minutes to 6 hours, until done.
async fn fill_dates(db: PgPool, artist_id: i64) {
    if !metadata::use_skyhook(&db).await.unwrap_or(false) {
        return;
    }
    let Err(e) = fill_dates_pass(&db, artist_id).await else { return };
    let first = {
        let mut pending = DATE_RETRIES.lock().unwrap();
        !pending.contains(&artist_id) && {
            pending.push(artist_id);
            true
        }
    };
    if !first {
        return tracing::warn!("{e:#}; a retry is already scheduled");
    }
    tokio::spawn(async move {
        let mut e = e;
        for attempt in 0u32.. {
            let wait = std::time::Duration::from_secs((300u64 << attempt.min(7)).min(6 * 3600));
            tracing::warn!("{e:#}; retrying in {} min", wait.as_secs() / 60);
            tokio::time::sleep(wait).await;
            match fill_dates_pass(&db, artist_id).await {
                Ok(()) => break,
                Err(next) => e = next,
            }
        }
        DATE_RETRIES.lock().unwrap().retain(|&a| a != artist_id);
    });
}

/// One pass over the artist's undated albums; stops at the first MusicBrainz error (usually MusicBrainz being busy).
async fn fill_dates_pass(db: &PgPool, artist_id: i64) -> anyhow::Result<()> {
    let rows: Vec<(i64, Uuid)> =
        sqlx::query_as("SELECT id, mbid FROM release_groups WHERE artist_id = $1 AND first_release_date = ''").bind(artist_id).fetch_all(db).await?;
    for (id, mbid) in rows {
        let d = metadata::release_group_date(db, &mbid).await.with_context(|| format!("Could not fetch the release date of {mbid}"))?;
        if !d.is_empty() {
            sqlx::query("UPDATE release_groups SET first_release_date = $1 WHERE id = $2").bind(d).bind(id).execute(db).await?;
        }
    }
    Ok(())
}

/// Ticked checkboxes arrive as repeated `mbid` fields.
async fn bulk_add(_: User, State(s): State<AppState>, Form(f): Form<Vec<(String, String)>>) -> Result<Response, AppError> {
    for (k, v) in f {
        if k != "mbid" {
            continue;
        }
        if let Some(name) = v.strip_prefix("ignore:") {
            sqlx::query("INSERT INTO ignored_artist_names SELECT norm_name($1) ON CONFLICT DO NOTHING").bind(name).execute(&s.db).await?;
            continue;
        }
        // `<mbid>:<tag name>`: the tag name is hidden from suggestions once added, since the
        // MusicBrainz name may differ from the tag and would otherwise keep it suggested.
        let (id, tag) = v.split_once(':').unwrap_or((v.as_str(), ""));
        let Ok(mbid) = Uuid::parse_str(id) else { continue };
        // One bad artist must not stop the rest.
        match insert_artist(&s.db, mbid).await {
            Ok(_) => {
                if !tag.is_empty() {
                    sqlx::query("INSERT INTO ignored_artist_names SELECT norm_name($1) ON CONFLICT DO NOTHING").bind(tag).execute(&s.db).await?;
                }
            }
            Err(e) => tracing::warn!("bulk add {mbid}: {e:#}"),
        }
    }
    match_files(&s.db).await?;
    Ok(Redirect::to("/artists").into_response())
}

/// Confident only when exactly one result's key equals `key`; otherwise the top result as a guess.
/// Keys come from `norm_keys`, so they match the SQL comparison exactly.
fn resolve(key: &str, results: Vec<(String, mb::Artist)>) -> (Option<mb::Artist>, Option<mb::Artist>) {
    let mut exact = results.iter().filter(|(k, _)| k == key);
    if let (Some((_, a)), None) = (exact.next(), exact.next()) {
        return (Some(a.clone()), None);
    }
    (None, results.into_iter().next().map(|(_, a)| a))
}

/// Same normalization as `suggestions_sql!` (unaccent, alphanumerics, lowercase).
async fn norm_keys(db: &PgPool, names: &[&str]) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT lower(regexp_replace(unaccent(n), '[^[:alnum:]]+', '', 'g')) FROM unnest($1::text[]) WITH ORDINALITY AS t(n, i) ORDER BY i")
        .bind(names)
        .fetch_all(db)
        .await
}

/// shortcut: in-memory, lost on restart and never expires; move to a table if stale results matter.
static SEARCH_CACHE: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, Vec<mb::Artist>>>> = std::sync::LazyLock::new(Default::default);

/// A tag name not yet added, with the artists it may be.
struct Suggestion {
    name: String,
    files: i64,
    /// Ticked when exactly one artist has the same name; it is then `choices[0]`.
    confident: bool,
    choices: Vec<mb::Artist>,
}

#[derive(Template)]
#[template(path = "library_suggestions.html")]
struct SuggestionsFragment {
    rows: Vec<Suggestion>,
    /// Offset of the next page, when there is one.
    next: Option<i64>,
}

#[derive(Deserialize)]
struct PageQuery {
    #[serde(default)]
    offset: i64,
}

const PAGE: i64 = 20;

/// Metadata search for a tag name (cached): the confident pick, if any, and all results.
async fn lookup_artist(db: &PgPool, skyhook: bool, name: &str) -> Result<(Option<mb::Artist>, Vec<mb::Artist>), sqlx::Error> {
    let cached = SEARCH_CACHE.lock().unwrap().get(name).cloned();
    let found = match cached {
        Some(r) => r,
        None => {
            let r = if skyhook { skyhook::search_artists(name).await } else { mb::search_artists(name).await };
            match r {
                Ok(r) => {
                    SEARCH_CACHE.lock().unwrap().insert(name.to_string(), r.clone());
                    r
                }
                // Errors are not cached, so the next visit retries.
                Err(_) => Vec::new(),
            }
        }
    };
    let key = norm_keys(db, &[name]).await?.pop().unwrap_or_default();
    let found_names: Vec<&str> = found.iter().map(|a| a.name.as_str()).collect();
    let keyed = norm_keys(db, &found_names).await?.into_iter().zip(found.iter().cloned()).collect();
    Ok((resolve(&key, keyed).0, found))
}

/// After a scan: adds every suggested artist with a confident match; the rest wait on the Library page.
async fn add_confident_artists(db: &PgPool) -> anyhow::Result<usize> {
    let names: Vec<(String, i64)> = sqlx::query_as(suggestions_sql!()).fetch_all(db).await?;
    let skyhook = metadata::use_skyhook(db).await?;
    let mut added = 0;
    for (name, _) in names {
        let Some(a) = lookup_artist(db, skyhook, &name).await?.0 else { continue };
        let Ok(id) = Uuid::parse_str(&a.id) else { continue };
        // One failing artist must not stop the rest.
        match insert_artist(db, id).await {
            Ok((_, new)) => added += usize::from(new),
            Err(e) => tracing::warn!("auto-adding {name}: {e:#}"),
        }
    }
    if added > 0 {
        match_files(db).await?;
    }
    Ok(added)
}

/// Loaded by htmx a page at a time: one metadata search per name (MusicBrainz is throttled to 1/s).
async fn suggestions(_: User, State(s): State<AppState>, Query(q): Query<PageQuery>) -> Result<Response, AppError> {
    // One extra row tells whether there is a next page.
    let mut names: Vec<(String, i64)> =
        sqlx::query_as(concat!(suggestions_sql!(), " LIMIT $1 OFFSET $2")).bind(PAGE + 1).bind(q.offset).fetch_all(&s.db).await?;
    let next = (names.len() as i64 > PAGE).then_some(q.offset + PAGE);
    names.truncate(PAGE as usize);
    let skyhook = metadata::use_skyhook(&s.db).await?;
    let mut rows = Vec::new();
    for (name, files) in names {
        let (pick, found) = lookup_artist(&s.db, skyhook, &name).await?;
        let confident = pick.is_some();
        let pick_id = pick.as_ref().map(|a| a.id.clone());
        let mut choices: Vec<mb::Artist> = pick.into_iter().collect();
        choices.extend(found.into_iter().filter(|a| pick_id.as_ref() != Some(&a.id)).take(5));
        rows.push(Suggestion { name, files, confident, choices });
    }
    render(SuggestionsFragment { rows, next })
}

#[derive(sqlx::FromRow)]
struct AlbumRow {
    id: i64,
    mbid: String,
    title: String,
    primary_type: String,
    secondary_types: Vec<String>,
    first_release_date: String,
    monitored: bool,
    custom: bool,
    files: i64,
}

impl AlbumRow {
    /// Monitored, released and without files; `today` as YYYY-MM-DD (shorter dates compare fine).
    fn missing(&self, today: &str) -> bool {
        self.monitored && self.files == 0 && !self.first_release_date.is_empty() && self.first_release_date.as_str() <= today
    }

    /// The filter chips this album falls under, for `list_filter.html`.
    fn cats(&self, today: &str) -> String {
        let mut cats = vec![if self.monitored { "monitored" } else { "unmonitored" }];
        if self.files > 0 {
            cats.push("files");
        }
        if self.missing(today) {
            cats.push("missing");
        }
        cats.join("|")
    }
}

#[derive(Template)]
#[template(path = "artist.html")]
struct ArtistPage {
    user: Option<User>,
    id: i64,
    mbid: String,
    name: String,
    custom: bool,
    disambiguation: String,
    albums: Vec<AlbumRow>,
    chips: Vec<Chip>,
    /// Primary and secondary types of these albums.
    types: Vec<String>,
    today: String,
    refreshed: Refreshed,
    monitor_new: bool,
    /// Option the monitor dialog opens on (see `current_option`).
    monitor_option: &'static str,
    root_folder: i64,
    quality_profile: i64,
    metadata_profile: i64,
    profiles: Choices,
    monitored: usize,
    /// Files waiting in the review queue.
    to_review: usize,
    has_files: bool,
    source: &'static str,
    /// (id, label, on this artist)
    tags: Vec<(i64, String, bool)>,
    /// This artist's as (label, color).
    own_tags: Vec<(String, String)>,
    /// Whether similar artists can be looked up.
    suggestions: bool,
}

#[derive(Deserialize)]
struct Refreshed {
    added: Option<u64>,
    removed: Option<u64>,
}

#[derive(Template)]
#[template(path = "artists_progress.html")]
struct RefreshProgress {
    /// (refreshed, to refresh); None when no refresh is running.
    p: Option<(usize, usize)>,
    skyhook: bool,
}

#[derive(Deserialize)]
struct Watching {
    #[serde(default)]
    watching: bool,
}

/// Refresh-all progress; once a refresh the page was watching ends, the page reloads to show the new album counts.
async fn refresh_progress(_: User, State(s): State<AppState>, Query(w): Query<Watching>) -> Result<Response, AppError> {
    let p = *REFRESH_PROGRESS.lock().unwrap();
    if p.is_none() && w.watching {
        return Ok(([("HX-Refresh", "true")], "").into_response());
    }
    render(RefreshProgress { p, skyhook: metadata::use_skyhook(&s.db).await? })
}

/// Marks every artist due, then refreshes them in the background like the hourly pass.
async fn refresh_all(_: User, State(s): State<AppState>) -> Result<Response, AppError> {
    sqlx::query("UPDATE artists SET refreshed_at = NULL").execute(&s.db).await?;
    let db = s.db.clone();
    tokio::spawn(async move {
        if let Err(e) = refresh_due(&db).await {
            tracing::warn!("Artist refresh failed: {e:#}");
        }
    });
    render(RefreshProgress { p: Some((0, 0)), skyhook: metadata::use_skyhook(&s.db).await? })
}

#[derive(Deserialize)]
struct Selected {
    ids: String,
}

/// Marks the selected artists due, then refreshes them in the background, after the current run if one is going.
async fn refresh_selected(_: User, State(s): State<AppState>, Form(f): Form<Selected>) -> Result<Response, AppError> {
    let marked = sqlx::query("UPDATE artists SET refreshed_at = NULL WHERE id = ANY($1) AND NOT custom").bind(id_list(&f.ids)).execute(&s.db).await?;
    if marked.rows_affected() == 0 {
        let why = r#"<div id="refresh-progress" class="notification is-warning" role="status">Nothing to refresh: custom artists have no online source.</div>"#;
        return Ok(axum::response::Html(why).into_response());
    }
    let db = s.db.clone();
    tokio::spawn(async move {
        let _running = REFRESH_RUNNING.lock().await;
        if let Err(e) = refresh_due_locked(&db).await {
            tracing::warn!("Artist refresh failed: {e:#}");
        }
    });
    render(RefreshProgress { p: Some((0, 0)), skyhook: metadata::use_skyhook(&s.db).await? })
}

async fn refresh_artist(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let counts = refresh_one(&s.db, id).await?.map(|(added, removed)| format!("?added={added}&removed={removed}")).unwrap_or_default();
    Ok(Redirect::to(&format!("/artists/{id}{counts}")).into_response())
}

/// Fetches an artist's album list again: (albums added, albums removed), or None for a custom artist, which has no source.
pub(crate) async fn refresh_one(db: &PgPool, id: i64) -> anyhow::Result<Option<(u64, u64)>> {
    let (mbid, custom): (Uuid, bool) = sqlx::query_as("SELECT mbid, custom FROM artists WHERE id = $1").bind(id).fetch_one(db).await?;
    if custom {
        return Ok(None);
    }
    let (_, added, removed) = refresh(db, mbid, None).await?;
    tokio::spawn(fill_dates(db.clone(), id));
    match_files(db).await?;
    Ok(Some((added, removed)))
}

/// The artist's own row, for its page and `toggle_monitor`.
#[derive(sqlx::FromRow)]
struct ArtistInfo {
    mbid: String,
    name: String,
    custom: bool,
    disambiguation: String,
    monitor_new: bool,
    root_folder: i64,
    quality_profile: i64,
    metadata_profile: i64,
}

async fn artist_info(db: &PgPool, id: i64) -> Result<Option<ArtistInfo>, sqlx::Error> {
    sqlx::query_as(
        "SELECT mbid::text AS mbid, name, custom, disambiguation, monitor_new, root_folder_id AS root_folder,
                coalesce(quality_profile_id, 0) AS quality_profile, metadata_profile_id AS metadata_profile
         FROM artists WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(db)
    .await
}

/// The artist's albums and what the page works out from which of them are monitored.
struct ArtistAlbums {
    albums: Vec<AlbumRow>,
    chips: Vec<Chip>,
    today: String,
    monitor_option: &'static str,
    monitored: usize,
}

async fn artist_albums(db: &PgPool, id: i64) -> Result<ArtistAlbums, sqlx::Error> {
    let albums: Vec<AlbumRow> = sqlx::query_as(
        "SELECT r.id, r.mbid::text AS mbid, r.title, r.primary_type, r.secondary_types, r.first_release_date, r.monitored, r.custom, count(f.id) AS files
         FROM release_groups r LEFT JOIN files f ON f.release_group_id = r.id
         WHERE r.artist_id = $1 GROUP BY r.id ORDER BY r.first_release_date, r.title",
    )
    .bind(id)
    .fetch_all(db)
    .await?;
    let monitored: Vec<i64> = albums.iter().filter(|a| a.monitored).map(|a| a.id).collect();
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let monitor_option = current_option(&monitored, &pickable_albums(db, id).await?, &today);
    let cats: Vec<String> = albums.iter().map(|a| a.cats(&today)).collect();
    let chips = chips(
        &[("monitored", "Monitored"), ("unmonitored", "Not monitored"), ("files", "Have files"), ("missing", "Missing")],
        cats.iter().map(String::as_str),
    );
    Ok(ArtistAlbums { albums, chips, today, monitor_option, monitored: monitored.len() })
}

async fn artist(user: User, State(s): State<AppState>, Path(id): Path<String>, Query(refreshed): Query<Refreshed>) -> Result<Response, AppError> {
    let Some(id) = slug_id(&id) else { return Ok(Redirect::to("/artists").into_response()) };
    let Some(ArtistInfo { mbid, name, custom, disambiguation, monitor_new, root_folder, quality_profile, metadata_profile }) = artist_info(&s.db, id).await?
    else {
        return Ok(Redirect::to("/artists").into_response());
    };
    let ArtistAlbums { albums, chips, today, monitor_option, monitored } = artist_albums(&s.db, id).await?;
    let types: std::collections::BTreeSet<&String> =
        albums.iter().flat_map(|a| std::iter::once(&a.primary_type).chain(&a.secondary_types)).filter(|t| !t.is_empty()).collect();
    let types = types.into_iter().cloned().collect();
    let to_review = review_rows(&s.db, Scope { artist: Some(id), ..Default::default() }).await?.len();
    let has_files = albums.iter().any(|a| a.files > 0);
    let own_tags: Vec<i64> = sqlx::query_scalar("SELECT tag_id FROM artist_tags WHERE artist_id = $1").bind(id).fetch_all(&s.db).await?;
    render(ArtistPage {
        user: Some(user),
        id,
        mbid,
        name,
        custom,
        disambiguation,
        albums,
        chips,
        types,
        today,
        refreshed,
        monitor_new,
        monitor_option,
        root_folder,
        quality_profile,
        metadata_profile,
        profiles: Choices::load(&s.db).await?,
        monitored,
        to_review,
        has_files,
        source: metadata::source_name(&s.db).await?,
        tags: crate::tags::choices(&s.db, &own_tags).await?,
        own_tags: crate::tags::colored(&s.db).await?.into_iter().filter(|t| own_tags.contains(&t.0)).map(|t| (t.1, t.2)).collect(),
        suggestions: crate::suggestions::enabled(&s.db).await?,
    })
}

#[derive(sqlx::FromRow)]
pub(crate) struct TrackFile {
    id: i64,
    /// Only selected by the Wanted page, which loads many albums at once.
    #[sqlx(default)]
    pub(crate) release_group_id: Option<i64>,
    disc: Option<i32>,
    track: Option<i32>,
    title: Option<String>,
    format: String,
    path: String,
    mb_recording_id: Option<String>,
    duration: Option<i32>,
}

/// A row of the album page: a MusicBrainz track, a file, or both.
pub(crate) struct TrackRow {
    pub(crate) disc: Option<i32>,
    pub(crate) track: Option<i32>,
    pub(crate) title: String,
    /// Seconds.
    pub(crate) duration: Option<i32>,
    /// (format, path, file id)
    pub(crate) file: Option<(String, String, i64)>,
}

impl TrackRow {
    /// Duration as `m:ss`, empty when unknown.
    fn length(&self) -> String {
        self.duration.map(clock).unwrap_or_default()
    }
}

/// Seconds as `m:ss`.
pub(crate) fn clock(secs: i32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

#[derive(Deserialize)]
struct AlbumQuery {
    /// "missing", "imported", or anything else for all songs.
    #[serde(default)]
    show: String,
}

#[derive(Template)]
#[template(path = "album.html")]
struct AlbumPage {
    user: Option<User>,
    artist_id: i64,
    artist: String,
    album: AlbumRow,
    rows: Vec<TrackRow>,
    show: String,
    missing: usize,
    imported: usize,
    /// Files waiting in the review queue.
    to_review: usize,
    /// Files "Delete files" deletes.
    deletable: usize,
    tracklist_error: bool,
    custom_songs: Vec<crate::custom::Song>,
    source: &'static str,
}

impl AlbumPage {
    fn custom_song(&self, t: &TrackRow) -> Option<&crate::custom::Song> {
        self.custom_songs.iter().find(|c| t.disc == Some(c.disc) && t.track == Some(c.position))
    }
}

/// Pairs tracks with files by MusicBrainz recording ID, else by disc and track number.
/// Files that match no track are appended.
pub(crate) fn merge_tracks(tracks: Vec<mb::Track>, mut files: Vec<TrackFile>) -> Vec<TrackRow> {
    let mut rows: Vec<TrackRow> = tracks
        .into_iter()
        .map(|t| {
            let i = files
                .iter()
                .position(|f| f.mb_recording_id.as_deref() == Some(t.recording_id.as_str()))
                .or_else(|| files.iter().position(|f| f.disc.unwrap_or(1) == t.disc && f.track == Some(t.position)));
            let f = i.map(|i| files.remove(i));
            TrackRow {
                disc: Some(t.disc),
                track: Some(t.position),
                title: t.title,
                duration: t.length_ms.map(|ms| (ms + 500) / 1000).or(f.as_ref().and_then(|f| f.duration)),
                file: f.map(|f| (f.format, f.path, f.id)),
            }
        })
        .collect();
    rows.extend(files.into_iter().map(|f| TrackRow {
        disc: f.disc,
        track: f.track,
        title: f.title.unwrap_or_default(),
        duration: f.duration,
        file: Some((f.format, f.path, f.id)),
    }));
    rows
}

async fn album(user: User, State(s): State<AppState>, Path(id): Path<String>, Query(q): Query<AlbumQuery>) -> Result<Response, AppError> {
    let Some(id) = slug_id(&id) else { return Ok(Redirect::to("/artists").into_response()) };
    let Some((artist_id, artist)) =
        sqlx::query_as::<_, (i64, String)>("SELECT a.id, a.name FROM release_groups r JOIN artists a ON a.id = r.artist_id WHERE r.id = $1")
            .bind(id)
            .fetch_optional(&s.db)
            .await?
    else {
        return Ok(Redirect::to("/artists").into_response());
    };
    let album: AlbumRow = sqlx::query_as(
        "SELECT r.id, r.mbid::text AS mbid, r.title, r.primary_type, r.secondary_types, r.first_release_date, r.monitored, r.custom, count(f.id) AS files
         FROM release_groups r LEFT JOIN files f ON f.release_group_id = r.id WHERE r.id = $1 GROUP BY r.id",
    )
    .bind(id)
    .fetch_one(&s.db)
    .await?;
    let files = sqlx::query_as(
        "SELECT id, disc, track, title, format, path, mb_recording_id, duration FROM files WHERE release_group_id = $1
         ORDER BY disc NULLS LAST, track NULLS LAST, path",
    )
    .bind(id)
    .fetch_all(&s.db)
    .await?;
    let (tracks, tracklist_error) = match cached_tracklist(&s.db, id, &album.mbid).await {
        Ok(t) => (t, false),
        Err(e) => {
            tracing::warn!("tracklist for {}: {e:#}", album.mbid);
            (Vec::new(), true)
        }
    };
    let mut rows = merge_tracks(tracks, files);
    let missing = rows.iter().filter(|r| r.file.is_none()).count();
    let imported = rows.len() - missing;
    match q.show.as_str() {
        "missing" => rows.retain(|r| r.file.is_none()),
        "imported" => rows.retain(|r| r.file.is_some()),
        _ => {}
    }
    let custom_songs = crate::custom::songs(&s.db, id).await?;
    let to_review = review_rows(&s.db, Scope { album: Some(id), ..Default::default() }).await?.len();
    render(AlbumPage {
        user: Some(user),
        artist_id,
        artist,
        album,
        rows,
        show: q.show,
        missing,
        imported,
        to_review,
        deletable: sure_files(&s.db, id).await?.len(),
        tracklist_error,
        custom_songs,
        source: metadata::source_name(&s.db).await?,
    })
}

#[derive(Template)]
#[template(path = "album_search.html")]
struct SearchModal {
    id: i64,
}

/// htmx fragment: the search modal; it loads its results itself so it opens at once.
#[derive(Template)]
#[template(
    source = r#"<div class="notification {% if sent %}is-success{% else %}is-warning{% endif %} is-light mb-4" role="status"><button class="delete" aria-label="Dismiss" onclick="this.parentElement.remove()"></button>{{ note }}{% if sent %} <a href="/downloads">See Downloads</a>{% endif %}</div>"#,
    ext = "html"
)]
struct FindResult {
    note: String,
    sent: bool,
}

/// The album page's "Find and download": searches now and says what happened instead of leaving the page.
async fn find_album(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let note = crate::downloads::search_album_now(&s.db, id).await.unwrap_or_else(|e| format!("Search failed: {e:#}"));
    render(FindResult { sent: note.starts_with("Sent"), note })
}

async fn search_modal(_: User, Path(id): Path<i64>) -> Result<Response, AppError> {
    render(SearchModal { id })
}

/// One place to search: a slskd or yt-dlp client, or one indexer feed.
enum Source {
    Client(crate::sources::ClientRow),
    /// (label, feed URL, API key)
    Feed(String, String, String),
}

impl Source {
    fn label(&self) -> &str {
        match self {
            Source::Client(c) => &c.name,
            Source::Feed(l, ..) => l,
        }
    }

    async fn search(self, query: &str) -> Found {
        match self {
            Source::Client(c) => {
                let found = async {
                    match c.connect().await? {
                        crate::sources::Client::Slskd(x) => x.search(query, &c.name).await,
                        crate::sources::Client::Ytdlp => crate::sources::ytdlp::search(c.id, query, &c.name).await,
                        crate::sources::Client::Qbit(_) => unreachable!("filtered out"),
                    }
                };
                (c.name.clone(), found.await)
            }
            Source::Feed(label, feed, key) => {
                let found = crate::sources::torznab::search(&feed, &key, query).await;
                (label, found)
            }
        }
    }
}

/// Problem shown when tags leave nothing to search.
pub(crate) const NO_FIT: &str = "No indexer fits this artist's tags; change the tags of the artist or of an indexer.";

/// Every enabled slskd and yt-dlp client and every indexer feed that serves the album's artist, plus problems to show (e.g. no
/// indexer set up). An indexer with tags only serves artists sharing one.
async fn search_sources(db: &PgPool, album: i64) -> anyhow::Result<(Vec<Source>, Vec<String>)> {
    use crate::sources::torznab;
    let mut sources: Vec<Source> = crate::sources::ClientRow::enabled(db).await?.into_iter().filter(|c| !c.takes_torrents()).map(Source::Client).collect();
    let mut indexers: Vec<_> = torznab::IndexerRow::all(db).await?.into_iter().filter(|i| i.enabled).collect();
    let mut errors = Vec::new();
    if indexers.is_empty() && sources.is_empty() {
        errors.push("No indexer is set up; add one on the Indexers page.".into());
    }
    let tags: Vec<i64> = sqlx::query_scalar("SELECT t.tag_id FROM artist_tags t JOIN release_groups r ON r.artist_id = t.artist_id WHERE r.id = $1")
        .bind(album)
        .fetch_all(db)
        .await?;
    indexers.retain(|i| i.tags.is_empty() || i.tags.iter().any(|t| tags.contains(t)));
    if errors.is_empty() && indexers.is_empty() && sources.is_empty() {
        errors.push(NO_FIT.into());
    }
    for ix in indexers {
        let (found, err) = ix.feeds().await;
        errors.extend(err);
        sources.extend(found.into_iter().map(|(label, url)| Source::Feed(label, url, ix.api_key.clone())));
    }
    Ok((sources, errors))
}

/// (artist, album) of a release group, as searched for.
pub(crate) async fn album_names(db: &PgPool, id: i64) -> Result<(String, String), sqlx::Error> {
    sqlx::query_as("SELECT a.name, r.title FROM release_groups r JOIN artists a ON a.id = r.artist_id WHERE r.id = $1").bind(id).fetch_one(db).await
}

#[derive(Template)]
#[template(path = "album_search_results.html")]
struct SearchResults {
    errors: Vec<String>,
    /// Labels of the sources, each loaded by its index.
    sources: Vec<String>,
    album_id: i64,
}

/// htmx fragment: the results table, with one row per source that loads that source's results.
async fn interactive_search(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let (sources, errors) = search_sources(&s.db, id).await?;
    let sources = sources.iter().map(|x| x.label().to_owned()).collect();
    render(SearchResults { errors, sources, album_id: id })
}

#[derive(Template)]
#[template(path = "album_search_rows.html")]
struct SearchRows {
    label: String,
    error: Option<String>,
    /// (score, release); Err holds why the release is rejected.
    results: Vec<(Result<i32, String>, crate::sources::torznab::Release)>,
    album_id: i64,
    /// Links ignored on the Downloads page; auto-search skips them, here they are only flagged.
    ignored: Vec<String>,
}

#[derive(Deserialize)]
struct SourceQuery {
    source: usize,
}

/// htmx fragment: table rows for one source, so each shows up as soon as it answers.
async fn search_source(_: User, State(s): State<AppState>, Path(id): Path<i64>, Query(q): Query<SourceQuery>) -> Result<Response, AppError> {
    let (artist, album) = album_names(&s.db, id).await?;
    let Some(source) = search_sources(&s.db, id).await?.0.into_iter().nth(q.source) else {
        return render(SearchRows {
            label: String::new(),
            error: Some("Indexers changed; search again.".into()),
            results: vec![],
            album_id: id,
            ignored: vec![],
        });
    };
    let (label, found) = source.search(&format!("{artist} {album}")).await;
    let formats = crate::settings::album_quality(&s.db, id).await?;
    let (results, error) = match found {
        Ok(f) => (f.into_iter().map(|r| (crate::sources::torznab::score(&r, &artist, &album, &formats), r)).collect(), None),
        Err(e) => (vec![], Some(format!("{e:#}"))),
    };
    let ignored = sqlx::query_scalar("SELECT link FROM downloads WHERE state = 'failed' AND message = 'Ignored'").fetch_all(&s.db).await?;
    render(SearchRows { label, error, results, album_id: id, ignored })
}

/// Searches every source for one album: (results best first, rejected last; errors to show).
pub(crate) async fn search_album(db: &PgPool, id: i64) -> anyhow::Result<(Vec<(Result<i32, String>, crate::sources::torznab::Release)>, Vec<String>)> {
    let (artist, album) = album_names(db, id).await?;
    let (sources, mut errors) = search_sources(db, id).await?;
    let query = format!("{artist} {album}");
    let mut jobs = tokio::task::JoinSet::new();
    for source in sources {
        let query = query.clone();
        jobs.spawn(async move { source.search(&query).await });
    }
    let mut results = vec![];
    let formats = crate::settings::album_quality(db, id).await?;
    collect(&mut jobs, &mut results, &mut errors, &artist, &album, &formats).await?;
    Ok((results, errors))
}

type Found = (String, anyhow::Result<Vec<crate::sources::torznab::Release>>);

/// Waits for every search job and scores what they found, best first, rejected last.
async fn collect(
    jobs: &mut tokio::task::JoinSet<Found>,
    results: &mut Vec<(Result<i32, String>, crate::sources::torznab::Release)>,
    errors: &mut Vec<String>,
    artist: &str,
    album: &str,
    formats: &crate::sources::torznab::Quality,
) -> anyhow::Result<()> {
    use crate::sources::torznab;
    while let Some(done) = jobs.join_next().await {
        match done? {
            (_, Ok(found)) => results.extend(found.into_iter().map(|r| (torznab::score(&r, artist, album, formats), r))),
            (label, Err(e)) => errors.push(format!("{label}: {e:#}")),
        }
    }
    // Two indexers can reach the same tracker; keep one result per link.
    let mut seen = std::collections::HashSet::new();
    results.retain(|(_, r)| seen.insert(r.link.clone()));
    results.sort_by_key(|(s, _)| std::cmp::Reverse(s.as_ref().ok().copied())); // Some(_) > None, so rejected go last
    Ok(())
}

#[derive(Deserialize)]
struct GrabForm {
    link: String,
    album_id: i64,
    title: String,
}

#[derive(Template)]
#[template(
    source = r#"<span class="button is-small is-static {% if ok %}has-text-success{% else %}has-text-danger{% endif %}" title="{{ msg }}" aria-label="{{ msg }}"><span class="icon"><i class="fas {% if ok %}fa-check{% else %}fa-xmark{% endif %}"></i></span></span>"#,
    ext = "html"
)]
struct GrabStatus {
    ok: bool,
    msg: String,
}

/// htmx fragment: sends an indexer result to a download client and answers with a status tag.
async fn grab(_: User, State(s): State<AppState>, Form(f): Form<GrabForm>) -> Result<Response, AppError> {
    match send(&s.db, f.album_id, &f.title, &f.link).await {
        Ok(()) => render(GrabStatus { ok: true, msg: "Sent, see Downloads".into() }),
        Err(e) => render(GrabStatus { ok: false, msg: format!("{e:#}") }),
    }
}

/// Sends a release to the first enabled client that takes it, recorded in `downloads` (removed again if a client
/// refuses, then the next client is tried).
pub(crate) async fn send(db: &PgPool, album_id: i64, title: &str, link: &str) -> anyhow::Result<()> {
    send_unless(db, album_id, title, link, &[]).await.map(|_| ())
}

/// `send`, but false and nothing sent if the torrent's info hash is one of `known_bad`.
pub(crate) async fn send_unless(db: &PgPool, album_id: i64, title: &str, link: &str, known_bad: &[String]) -> anyhow::Result<bool> {
    let enabled = crate::sources::ClientRow::enabled(db).await?;
    let clients: Vec<_> = match crate::sources::link_client(link) {
        // A Soulseek or YouTube result can only go to the client that found it.
        Some(client) => enabled.into_iter().filter(|c| c.id == client).collect(),
        None => {
            anyhow::ensure!(["http://", "https://", "magnet:"].iter().any(|p| link.starts_with(p)), "Not a torrent URL or magnet link");
            enabled.into_iter().filter(|c| c.takes_torrents()).collect()
        }
    };
    anyhow::ensure!(!clients.is_empty(), "No enabled download client takes this; check Download clients.");
    // Resolved once, as indexers can limit downloads; its hash is how the torrent is found again.
    let torrent = match clients[0].takes_torrents() {
        true => Some(crate::sources::torrent_file::resolve(link).await.map_err(crate::sources::Outside::from_error)?),
        false => None,
    };
    if torrent.as_ref().is_some_and(|t| known_bad.contains(&t.hash)) {
        return Ok(false);
    }
    let mut errors = Vec::new();
    for c in clients {
        let id: i64 = sqlx::query_scalar("INSERT INTO downloads (release_group_id, title, client_id, link, hash) VALUES ($1, $2, $3, $4, $5) RETURNING id")
            .bind(album_id)
            .bind(title)
            .bind(c.id)
            .bind(link)
            .bind(torrent.as_ref().map_or("", |t| t.hash.as_str()))
            .fetch_one(db)
            .await?;
        match async { c.connect().await?.add(db, c.id, id, link, torrent.as_ref()).await }.await {
            Ok(()) => {
                let (artist, album) = album_names(db, album_id).await?;
                crate::notify::send(db, "grabbed", format!("Grabbed: {artist} – {album}"), format!("{title}\nSent to {}.", c.name));
                return Ok(true);
            }
            Err(e) => {
                sqlx::query("DELETE FROM downloads WHERE id = $1").bind(id).execute(db).await?;
                errors.push(format!("{}: {e:#}", c.name));
            }
        }
    }
    Err(crate::sources::Outside(errors.join("; ")).into())
}

/// Tracklist from `tracks`, fetched from the metadata source and stored when there is none or it is outdated.
pub(crate) async fn cached_tracklist(db: &PgPool, id: i64, mbid: &str) -> anyhow::Result<Vec<mb::Track>> {
    let q = "SELECT disc, position, title, recording_id, length_ms, format FROM tracks WHERE release_group_id = $1 ORDER BY disc, position";
    let fetched: bool = sqlx::query_scalar("SELECT tracks_fetched FROM release_groups WHERE id = $1").bind(id).fetch_one(db).await?;
    if !fetched {
        // What is stored (outdated, or typed before the album became official) stays until the source has a tracklist; asked again next time.
        let stored: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM tracks WHERE release_group_id = $1)").bind(id).fetch_one(db).await?;
        match metadata::tracklist(db, mbid).await {
            Ok(tracks) if tracks.is_empty() && stored => {}
            Ok(tracks) => store_tracklist(db, id, &tracks).await?,
            Err(e) if stored => tracing::warn!("Could not refetch the tracklist of {mbid}, keeping the stored one: {e:#}"),
            Err(e) => return Err(e),
        }
    }
    Ok(sqlx::query_as(q).bind(id).fetch_all(db).await?)
}

/// Replaces the album's stored tracklist. Songs the user added next to official ones stay; if all were typed
/// (the album was custom until now), the official tracklist takes their place.
async fn store_tracklist(db: &PgPool, id: i64, tracks: &[mb::Track]) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query(
        "DELETE FROM tracks WHERE release_group_id = $1 AND (NOT custom OR NOT EXISTS
             (SELECT 1 FROM tracks o WHERE o.release_group_id = $1 AND NOT o.custom))",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    for t in tracks {
        sqlx::query("INSERT INTO tracks VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT DO NOTHING")
            .bind(id)
            .bind(t.disc)
            .bind(t.position)
            .bind(&t.title)
            .bind(&t.recording_id)
            .bind(t.length_ms)
            .bind(&t.format)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("UPDATE release_groups SET tracks_fetched = true WHERE id = $1").bind(id).execute(&mut *tx).await?;
    tx.commit().await
}

#[derive(Deserialize)]
struct DeleteForm {
    #[serde(default)]
    delete_files: bool,
}

/// Deletes these files from disk and their rows. Library files are hardlinks, so torrents keep seeding.
async fn remove_files(db: &PgPool, ids: &[i64]) -> anyhow::Result<()> {
    let paths: Vec<String> = sqlx::query_scalar("SELECT path FROM files WHERE id = ANY($1)").bind(ids).fetch_all(db).await?;
    for p in &paths {
        match tokio::fs::remove_file(p).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e).with_context(|| format!("deleting {p}")),
            _ => sqlx::query("DELETE FROM files WHERE path = $1").bind(p).execute(db).await?,
        };
    }
    if !paths.is_empty() {
        crate::notify::library_changed(db);
    }
    Ok(())
}

/// The album's files that surely are its own, which "Delete files" deletes: not the unsure matches in the review queue, which may be another album's.
pub(crate) async fn sure_files(db: &PgPool, album: i64) -> Result<Vec<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM files WHERE release_group_id = $1 AND match_confidence >= $2")
        .bind(album)
        .bind(review_below(db).await?)
        .fetch_all(db)
        .await
}

/// Removes the artist (albums and downloads cascade); its files stay on disk unless asked, unsure matches always.
async fn delete_artist(_: User, State(s): State<AppState>, Path(id): Path<i64>, Form(f): Form<DeleteForm>) -> Result<Response, AppError> {
    if f.delete_files {
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT f.id FROM files f JOIN release_groups r ON r.id = f.release_group_id WHERE r.artist_id = $1 AND f.match_confidence >= $2",
        )
        .bind(id)
        .bind(review_below(&s.db).await?)
        .fetch_all(&s.db)
        .await?;
        remove_files(&s.db, &ids).await?;
    }
    sqlx::query("DELETE FROM artists WHERE id = $1").bind(id).execute(&s.db).await?;
    Ok(Redirect::to("/artists").into_response())
}

/// Deletes the album's files, except unsure matches, and unmonitors it; the album itself comes from MusicBrainz and stays listed.
async fn delete_album(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    // Spawned so that leaving the page can't stop it halfway.
    tokio::spawn(async move {
        remove_files(&s.db, &sure_files(&s.db, id).await?).await?;
        // Before the import is forgotten, or a search in between would grab the album again.
        sqlx::query("UPDATE release_groups SET monitored = false WHERE id = $1").bind(id).execute(&s.db).await?;
        crate::downloads::forget_imported(&s.db, id).await
    })
    .await??;
    Ok(Redirect::to(&format!("/albums/{id}")).into_response())
}

async fn delete_song(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    // Spawned so that leaving the page can't stop it halfway.
    let album = tokio::spawn(async move {
        let album: Option<i64> = sqlx::query_scalar("SELECT coalesce(manual_release_group_id, release_group_id) FROM files WHERE id = $1")
            .bind(id)
            .fetch_optional(&s.db)
            .await?
            .flatten();
        let sure = match album {
            Some(album) => sure_files(&s.db, album).await?.contains(&id),
            None => false,
        };
        remove_files(&s.db, &[id]).await?;
        if let Some(album) = album {
            // The album's last song: as in `delete_album`, or auto search would grab the album again.
            if sure && sure_files(&s.db, album).await?.is_empty() {
                sqlx::query("UPDATE release_groups SET monitored = false WHERE id = $1").bind(album).execute(&s.db).await?;
            }
            crate::downloads::forget_imported(&s.db, album).await?;
        }
        anyhow::Ok(album)
    })
    .await??;
    Ok(Redirect::to(&album.map_or("/library".into(), |a| format!("/albums/{a}"))).into_response())
}

#[derive(Template)]
#[template(path = "monitor_changed.html")]
struct MonitorChanged {
    id: i64,
    name: String,
    disambiguation: String,
    monitor_new: bool,
    root_folder: i64,
    quality_profile: i64,
    metadata_profile: i64,
    monitor_option: &'static str,
    monitored: usize,
    albums: Vec<AlbumRow>,
    chips: Vec<Chip>,
    today: String,
    /// The clicked one of `albums`.
    clicked: usize,
    /// The sidebar's Wanted badge, as HTML.
    wanted: String,
}

/// htmx fragment: monitors the album or stops it, and updates every part of the page that shows it.
async fn toggle_monitor(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let gone = || Ok((axum::http::StatusCode::NOT_FOUND, "This album is no longer in Zuppa.").into_response());
    let artist: Option<i64> =
        sqlx::query_scalar("UPDATE release_groups SET monitored = NOT monitored WHERE id = $1 RETURNING artist_id").bind(id).fetch_optional(&s.db).await?;
    let Some(artist) = artist else { return gone() };
    let Some(info) = artist_info(&s.db, artist).await? else { return gone() };
    let ArtistAlbums { albums, chips, today, monitor_option, monitored } = artist_albums(&s.db, artist).await?;
    let Some(clicked) = albums.iter().position(|a| a.id == id) else { return gone() };
    render(MonitorChanged {
        id: artist,
        name: info.name,
        disambiguation: info.disambiguation,
        monitor_new: info.monitor_new,
        root_folder: info.root_folder,
        quality_profile: info.quality_profile,
        metadata_profile: info.metadata_profile,
        monitor_option,
        monitored,
        albums,
        chips,
        today,
        clicked,
        wanted: crate::wanted::badge(&s.db).await?,
    })
}

#[derive(Template)]
#[template(path = "library.html")]
struct LibraryPage {
    user: Option<User>,
    paths: Vec<String>,
    scan: ScanStatus,
    /// Tag names of unmatched files whose artist is not added yet.
    suggestions: i64,
}

/// The part of the Library page that changes during a scan; polls itself while one is active.
#[derive(Template)]
#[template(path = "library_scan.html")]
struct ScanStatus {
    last_scan: String,
    scanning: bool,
    formats: Vec<(String, i64)>,
    /// (total, with artist+album+title, with MusicBrainz recording ID, matched to an album)
    tagged: (i64, i64, i64, i64),
}

impl ScanStatus {
    async fn load(db: &PgPool) -> Result<Self, sqlx::Error> {
        Ok(Self {
            // Read first: a scan that ends meanwhile is then caught by the next poll.
            scanning: crate::jobs::is_active(db, "library_scan").await?,
            last_scan: setting(db, "library.last_scan").await?.unwrap_or_default(),
            formats: sqlx::query_as("SELECT format, count(*) FROM files GROUP BY format ORDER BY count(*) DESC").fetch_all(db).await?,
            tagged: sqlx::query_as(
                "SELECT count(*), count(*) FILTER (WHERE artist IS NOT NULL AND album IS NOT NULL AND title IS NOT NULL),
                        count(mb_recording_id), count(release_group_id) FROM files",
            )
            .fetch_one(db)
            .await?,
        })
    }
}

pub(crate) async fn setting(db: &PgPool, key: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT value FROM settings WHERE key = $1").bind(key).fetch_optional(db).await
}

/// A numeric setting, or `default` when unset or unparsable.
pub(crate) async fn setting_num<T: std::str::FromStr>(db: &PgPool, key: &str, default: T) -> Result<T, sqlx::Error> {
    Ok(setting(db, key).await?.and_then(|v| v.trim().parse().ok()).unwrap_or(default))
}

pub(crate) async fn set_setting(db: &PgPool, key: &str, value: &str) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO settings (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = $2")
        .bind(key)
        .bind(value)
        .execute(db)
        .await
        .map(drop)
}

async fn library(user: User, State(s): State<AppState>) -> Result<Response, AppError> {
    render(LibraryPage {
        user: Some(user),
        paths: root_paths(&s.db).await?,
        scan: ScanStatus::load(&s.db).await?,
        suggestions: sqlx::query_scalar(concat!("SELECT count(*) FROM (", suggestions_sql!(), ") x")).fetch_one(&s.db).await?,
    })
}

/// Polled during a scan; once it ends, the page reloads to show new suggestions and enable the Scan button.
async fn scan_status(_: User, State(s): State<AppState>) -> Result<Response, AppError> {
    let scan = ScanStatus::load(&s.db).await?;
    if !scan.scanning {
        return Ok(([("HX-Refresh", "true")], "").into_response());
    }
    render(scan)
}

/// Read-only: lists files, never changes them.
async fn scan_library(_: User, State(s): State<AppState>) -> Result<Response, AppError> {
    crate::jobs::enqueue_once(&s.db, "library_scan", serde_json::Value::Null).await?;
    Ok(Redirect::to("/library").into_response())
}

/// The `library_scan` job: scans, then AcoustID-matches, and records the outcome in `library.last_scan`.
pub(crate) async fn run_scan(db: &PgPool) -> anyhow::Result<()> {
    let (msg, result) = match scan_all(db).await {
        Ok((n, failed)) => {
            let mut msg = format!("{n} audio files found at {}.", chrono::Local::now().format("%Y-%m-%d %H:%M"));
            for e in failed {
                msg += &format!(" Skipped {e}.");
            }
            match add_tagged_artists(db).await {
                Ok(0) => {}
                Ok(k) => msg += &format!(" {k} artists added from MusicBrainz IDs in tags."),
                Err(e) => msg += &format!(" Adding tagged artists stopped: {e:#}"),
            }
            if let Err(e) = identify(db).await {
                msg += &format!(" AcoustID matching stopped: {e:#}");
            }
            match add_confident_artists(db).await {
                Ok(0) => {}
                Ok(k) => msg += &format!(" {k} artists added from tag names."),
                Err(e) => msg += &format!(" Adding artists from tag names stopped: {e:#}"),
            }
            (msg, Ok(()))
        }
        Err(e) => (format!("Scan failed: {e:#}"), Err(e)),
    };
    tracing::info!("library scan: {msg}");
    set_setting(db, "library.last_scan", &msg).await?;
    fill_tracklists(db.clone());
    write_images(db.clone());
    result
}

/// Adds every artist whose MusicBrainz ID is in the tags but not yet added. Albums start unmonitored.
async fn add_tagged_artists(db: &PgPool) -> anyhow::Result<usize> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT mb_artist_id FROM files f
         WHERE mb_artist_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM artists a WHERE a.mbid = f.mb_artist_id)",
    )
    .fetch_all(db)
    .await?;
    let mut added = 0;
    for id in ids {
        // One unknown or failing ID must not stop the rest.
        match insert_artist(db, id).await {
            Ok((_, new)) => added += usize::from(new),
            Err(e) => tracing::warn!("adding tagged artist {id}: {e:#}"),
        }
    }
    if added > 0 {
        match_files(db).await?;
    }
    Ok(added)
}

/// What an album's tag totals say about its completeness, before any tracklist is fetched.
#[derive(Debug, PartialEq)]
pub(crate) enum TagCheck {
    Complete,
    /// (files, tracks the tags announce)
    Short(usize, usize),
    /// Some file has no TRACKTOTAL.
    Unknown,
}

/// Compares each disc's file count with its TRACKTOTAL, and the discs present with DISCTOTAL.
/// Input: (disc, track_total, disc_total) per file.
pub(crate) fn tag_check(files: &[(Option<i32>, Option<i32>, Option<i32>)]) -> TagCheck {
    let mut discs: std::collections::BTreeMap<i32, (usize, usize)> = Default::default();
    let mut disc_total = 0;
    for (disc, tt, dt) in files {
        let Some(tt) = tt.filter(|&t| t > 0) else { return TagCheck::Unknown };
        let d = discs.entry(disc.unwrap_or(1)).or_default();
        d.0 += 1;
        d.1 = d.1.max(tt as usize);
        disc_total = disc_total.max(dt.unwrap_or(0));
    }
    let have: usize = discs.values().map(|d| d.0).sum();
    let mut want: usize = discs.values().map(|d| d.0.max(d.1)).sum();
    if (disc_total as usize) > discs.len() {
        // Whole discs missing: their size is unknown, count at least one track each.
        want += disc_total as usize - discs.len();
    }
    if want > have { TagCheck::Short(have, want) } else { TagCheck::Complete }
}

/// Monitored albums with files and no stored tracklist (an outdated one counts as stored), as (id, mbid, tag check).
pub(crate) async fn unchecked_albums(db: &PgPool) -> Result<Vec<(i64, String, TagCheck)>, sqlx::Error> {
    type Ints = Vec<Option<i32>>;
    let rows: Vec<(i64, String, Ints, Ints, Ints)> = sqlx::query_as(
        "SELECT r.id, r.mbid::text, array_agg(f.disc), array_agg(f.track_total), array_agg(f.disc_total)
         FROM release_groups r JOIN files f ON f.release_group_id = r.id
         WHERE r.monitored AND NOT r.tracks_fetched
           AND NOT EXISTS (SELECT 1 FROM tracks t WHERE t.release_group_id = r.id AND NOT t.custom) GROUP BY r.id",
    )
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, mbid, d, t, dt)| {
            let files: Vec<_> = d.into_iter().zip(t).zip(dt).map(|((d, t), dt)| (d, t, dt)).collect();
            (id, mbid, tag_check(&files))
        })
        .collect())
}

/// (tracklists done, to fetch) while `fill_tracklists_now` runs.
static TRACKLIST_PROGRESS: std::sync::Mutex<Option<(usize, usize)>> = std::sync::Mutex::new(None);

struct ClearTracklists;

impl Drop for ClearTracklists {
    fn drop(&mut self) {
        *TRACKLIST_PROGRESS.lock().unwrap() = None;
    }
}

/// True while `fill_tracklists_now` runs.
pub(crate) fn filling_tracklists() -> bool {
    TRACKLIST_PROGRESS.lock().unwrap().is_some()
}

/// Official albums with files whose tracklist is missing or outdated, as (id, mbid). Unmonitored ones too:
/// renaming needs their disc formats.
async fn outdated_tracklists(db: &PgPool) -> sqlx::Result<Vec<(i64, String)>> {
    sqlx::query_as(
        "SELECT r.id, r.mbid::text FROM release_groups r
         WHERE NOT r.tracks_fetched AND NOT r.custom AND EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id)
         ORDER BY r.monitored DESC, r.id",
    )
    .fetch_all(db)
    .await
}

/// Runs `fill_tracklists_now` in the background.
pub(crate) fn fill_tracklists(db: PgPool) {
    tokio::spawn(async move { fill_tracklists_now(&db).await });
}

/// Fetches the `outdated_tracklists`, one at a time. Does nothing if already running.
async fn fill_tracklists_now(db: &PgPool) {
    {
        let mut progress = TRACKLIST_PROGRESS.lock().unwrap();
        if progress.is_some() {
            return;
        }
        *progress = Some((0, 0));
    }
    let _clear = ClearTracklists;
    let todo = match outdated_tracklists(db).await {
        Ok(todo) => todo,
        Err(e) => return tracing::warn!("filling tracklists: {e:#}"),
    };
    for (i, (id, mbid)) in todo.iter().enumerate() {
        *TRACKLIST_PROGRESS.lock().unwrap() = Some((i, todo.len()));
        // One failing album must not stop the rest; it is retried after the next scan.
        if let Err(e) = cached_tracklist(db, *id, mbid).await {
            tracing::warn!("tracklist for {mbid}: {e:#}");
        }
    }
}

/// Marks everything fetched from the metadata source as outdated. Tracklists stay until new ones arrive; images go,
/// except picked ones and the empty rows that keep custom items from being looked up.
async fn mark_outdated(db: &PgPool) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query("UPDATE artists SET refreshed_at = NULL WHERE NOT custom").execute(&mut *tx).await?;
    // Not the albums whose songs were all typed as the source had none: `store_tracklist` would replace those.
    sqlx::query(
        "UPDATE release_groups r SET tracks_fetched = false WHERE NOT custom
           AND (EXISTS (SELECT 1 FROM tracks t WHERE t.release_group_id = r.id AND NOT t.custom)
                OR NOT EXISTS (SELECT 1 FROM tracks t WHERE t.release_group_id = r.id))",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM images WHERE NOT manual AND key NOT IN (SELECT 'artist:' || mbid FROM artists WHERE custom
                                                             UNION ALL SELECT 'cover:' || mbid FROM release_groups WHERE custom)",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// True from the click on Refetch all metadata until its background run ends.
static REFETCHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct ClearRefetch;

impl Drop for ClearRefetch {
    fn drop(&mut self) {
        REFETCHING.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Fetches artists, albums, tracklists and images again in the background. Does nothing if already running.
/// After a restart, the hourly refresh and `fill_tracklists` do what is left.
pub(crate) async fn start_refetch(db: &PgPool) -> sqlx::Result<()> {
    if REFETCHING.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return Ok(());
    }
    let clear = ClearRefetch;
    mark_outdated(db).await?;
    let db = db.clone();
    tokio::spawn(async move {
        let _clear = clear;
        // A run already going chose its artists or albums before they were marked: wait for it, then do the rest.
        let running = REFRESH_RUNNING.lock().await;
        if let Err(e) = refresh_due_locked(&db).await {
            tracing::warn!("Artist refresh failed: {e:#}");
        }
        drop(running);
        while filling_tracklists() {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        fill_tracklists_now(&db).await;
        write_images(db);
    });
    Ok(())
}

/// What a running refetch is doing: (stage, done, total); a total of 0 means it is starting.
pub(crate) fn refetch_progress() -> Option<(&'static str, usize, usize)> {
    if !REFETCHING.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let artists = *REFRESH_PROGRESS.lock().unwrap();
    let tracklists = *TRACKLIST_PROGRESS.lock().unwrap();
    Some(match (artists, tracklists) {
        (Some((done, total)), _) => ("Refreshing artist", done, total),
        (None, Some((done, total))) => ("Fetching tracklist", done, total),
        (None, None) => ("", 0, 0),
    })
}

/// The first root folder: the default for artists, where uploads wait, and the one `LIBRARY_PATH` sets.
pub(crate) const MAIN_ROOT: i64 = 1;

/// Path of the first root folder.
pub(crate) async fn library_path(db: &PgPool) -> Result<String, sqlx::Error> {
    sqlx::query_scalar("SELECT path FROM root_folders WHERE id = $1").bind(MAIN_ROOT).fetch_one(db).await
}

/// Paths of all root folders, the first one first.
pub(crate) async fn root_paths(db: &PgPool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT path FROM root_folders ORDER BY id").fetch_all(db).await
}

/// Changes the path of the first root folder. Refused when it would hold another one or be inside it,
/// as every file belongs to one root folder.
pub(crate) async fn set_library_path(db: &PgPool, path: &str) -> anyhow::Result<()> {
    let path = match path.trim().trim_end_matches('/') {
        "" => "/",
        p => p,
    };
    if overlaps(db, MAIN_ROOT, path).await? {
        return crate::custom::refuse(OVERLAPS);
    }
    sqlx::query("UPDATE root_folders SET path = $2 WHERE id = $1").bind(MAIN_ROOT).bind(path).execute(db).await?;
    Ok(())
}

pub(crate) const OVERLAPS: &str = "This folder is, holds or is inside another root folder. Pick a separate one.";

/// Whether `path` is, holds or is inside a root folder other than `id`, also through links.
pub(crate) async fn overlaps(db: &PgPool, id: i64, path: &str) -> sqlx::Result<bool> {
    let others: Vec<String> = sqlx::query_scalar("SELECT path FROM root_folders WHERE id <> $1").bind(id).fetch_all(db).await?;
    let nested = |a: &std::path::Path, b: &std::path::Path| a.starts_with(b) || b.starts_with(a);
    let real = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| p.into());
    Ok(others.iter().any(|o| nested(path.as_ref(), o.as_ref()) || nested(&real(path), &real(o))))
}

/// The root folders that can be written to: without those that are empty but had songs, as an unmounted drive leaves
/// its mount point behind. One that doesn't exist is still listed; `root_there` refuses it.
pub(crate) async fn mounted_roots(db: &PgPool) -> sqlx::Result<Vec<String>> {
    let all: Vec<(i64, String)> = sqlx::query_as("SELECT id, path FROM root_folders ORDER BY id").fetch_all(db).await?;
    let mut roots = Vec::with_capacity(all.len());
    for (id, path) in all {
        let empty = std::fs::read_dir(&path).is_ok_and(|mut d| d.next().is_none());
        if !empty || !sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM files WHERE root_folder_of(path) = $1)").bind(id).fetch_one(db).await? {
            roots.push(path);
        }
    }
    Ok(roots)
}

/// A root folder can't be written to now, but may be back later.
#[derive(Debug)]
pub(crate) struct RootGone(String);

impl std::fmt::Display for RootGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RootGone {}

/// Fails with `RootGone` when the root folder that holds `path` is gone, as when its drive isn't mounted: writing there
/// would put the songs on the system disk. `roots` come from `mounted_roots`.
pub(crate) fn root_there(roots: &[String], path: &std::path::Path) -> anyhow::Result<()> {
    match roots.iter().find(|r| path.starts_with(r)) {
        Some(root) if std::path::Path::new(root).is_dir() => Ok(()),
        Some(root) => Err(RootGone(format!("the root folder {root} is missing; check that its drive is mounted")).into()),
        None => Err(RootGone(format!(
            "{} is in no root folder, or in one that had songs and is now empty; check that its drive is mounted (if you emptied it yourself, create any folder in it)",
            path.display()
        ))
        .into()),
    }
}

/// Creates a folder and its parents below a root folder, but never the root folder itself.
pub(crate) fn create_folder(roots: &[String], dir: &std::path::Path) -> anyhow::Result<()> {
    root_there(roots, dir)?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating folder {}", dir.display()))
}

/// Creates the library folder at startup so a fresh install can scan right away. Not when it had songs:
/// then its drive isn't mounted (see `root_there`).
pub async fn ensure_root(db: &PgPool) -> Result<(), sqlx::Error> {
    let path = library_path(db).await?;
    let known: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM files WHERE starts_with(path, rtrim($1, '/') || '/'))").bind(&path).fetch_one(db).await?;
    if known {
        return Ok(());
    }
    if let Err(e) = std::fs::create_dir_all(&path) {
        tracing::warn!("creating library folder {path}: {e}");
    }
    Ok(())
}

/// Links files to added albums: MusicBrainz release-group ID in the tags (confidence 1.0),
/// else an AcoustID result on that album (confidence = AcoustID score, at least 0.5),
/// else the same album artist and album title ignoring case, accents and punctuation (0.8),
/// where the artist's sort name (often the Latin spelling) counts if no artist has that name, and an alias
/// if neither fits and only one artist does.
/// Recomputed from stored data, so adding an artist or rescanning both pick up new matches.
// shortcut: a file whose AcoustID recording is on several added albums (album + compilation), or a name match
// against two albums of the same normalized title, gets one of them at random; the review queue will settle those.
pub async fn match_files(db: &PgPool) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    sqlx::query(
        "UPDATE files SET release_group_id = manual_release_group_id,
                match_confidence = CASE WHEN manual_release_group_id IS NULL THEN NULL ELSE 1.0 END",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE files f SET release_group_id = r.id, match_confidence = 1.0
         FROM release_groups r WHERE f.release_group_id IS NULL AND lower(f.mb_release_group_id) = r.mbid::text",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE files f SET release_group_id = r.id, match_confidence = f.acoustid_score
         FROM release_groups r
         WHERE f.release_group_id IS NULL AND f.acoustid_score >= 0.5 AND r.mbid::text = ANY(f.acoustid_release_groups)",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(concat!(
        "UPDATE files f SET release_group_id = r.id, match_confidence = 0.8
         FROM release_groups r JOIN artists a ON a.id = r.artist_id
         WHERE f.release_group_id IS NULL
           AND lower(regexp_replace(unaccent(f.album), '[^[:alnum:]]+', '', 'g')) = lower(regexp_replace(unaccent(r.title), '[^[:alnum:]]+', '', 'g'))
           AND ",
        same_symbols!("f.album", "r.title"),
        " AND (norm_name(a.name) = norm_name(coalesce(f.album_artist, f.artist)) AND ",
        same_symbols!("a.name", "coalesce(f.album_artist, f.artist)"),
        "
                OR norm_name(a.name) IN (SELECT norm_name(x) FROM credit_names(coalesce(f.album_artist, f.artist)) x))",
    ))
    .execute(&mut *tx)
    .await?;
    sqlx::query(concat!(
        "UPDATE files f SET release_group_id = r.id, match_confidence = 0.8
         FROM release_groups r JOIN artists a ON a.id = r.artist_id
         WHERE f.release_group_id IS NULL AND norm_name(a.sort_name) <> ''
           AND norm_name(f.album) = norm_name(r.title) AND ",
        same_symbols!("f.album", "r.title"),
        "
           AND (norm_name(a.sort_name) = norm_name(coalesce(f.album_artist, f.artist))
                OR norm_name(a.sort_name) IN (SELECT norm_name(x) FROM credit_names(coalesce(f.album_artist, f.artist)) x))",
    ))
    .execute(&mut *tx)
    .await?;
    sqlx::query(concat!(
        "UPDATE files SET release_group_id = m.album, match_confidence = 0.8
         FROM (SELECT f.id, min(r.id) AS album FROM files f
               JOIN release_groups r ON norm_name(r.title) = norm_name(f.album) AND ",
        same_symbols!("f.album", "r.title"),
        "
               JOIN artists a ON a.id = r.artist_id
               WHERE f.release_group_id IS NULL
                 AND EXISTS (SELECT 1 FROM unnest(a.aliases) n WHERE norm_name(n) <> ''
                               AND (norm_name(n) = norm_name(coalesce(f.album_artist, f.artist))
                                    OR norm_name(n) IN (SELECT norm_name(x) FROM credit_names(coalesce(f.album_artist, f.artist)) x)))
               GROUP BY f.id HAVING count(DISTINCT a.id) = 1) m
         WHERE files.id = m.id",
    ))
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE files SET release_group_id = NULL, match_confidence = NULL WHERE ignored").execute(&mut *tx).await?;
    tx.commit().await
}

/// Fingerprints files that have none, then, if an AcoustID API key is set, looks up every file
/// not already matched by its tags. Each file is fingerprinted and looked up once.
// shortcut: fingerprints are kept when a file changes at the same path (retagging must not refingerprint);
// clear `fingerprint` on size change if replaced audio ever matters. fpcalc runs one file at a time.
async fn identify(db: &PgPool) -> anyhow::Result<()> {
    let todo: Vec<(i64, String)> = sqlx::query_as("SELECT id, path FROM files WHERE fingerprint IS NULL ORDER BY path").fetch_all(db).await?;
    for (id, path) in todo {
        let (duration, fp) = match acoustid::fingerprint(&path).await {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !std::path::Path::new(&path).exists() => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => anyhow::bail!("fpcalc (Chromaprint) is not installed"),
            Err(e) => {
                tracing::warn!("fingerprinting {path}: {e}");
                (0, String::new())
            }
        };
        sqlx::query("UPDATE files SET duration = $2, fingerprint = $3 WHERE id = $1").bind(id).bind(duration).bind(fp).execute(db).await?;
    }
    let Some(key) = setting(db, "acoustid.key").await?.filter(|k| !k.is_empty()) else { return Ok(()) };
    let todo: Vec<(i64, String, i32, String)> = sqlx::query_as(
        "SELECT id, path, duration, fingerprint FROM files
         WHERE fingerprint <> '' AND acoustid_score IS NULL AND match_confidence IS DISTINCT FROM 1.0 ORDER BY path",
    )
    .fetch_all(db)
    .await?;
    for (id, path, duration, fp) in todo {
        let (score, groups) = acoustid::lookup(&key, duration, &fp).await?.unwrap_or_else(|reason| {
            // Saved as "no match": the same fingerprint would be rejected on every scan.
            tracing::warn!("AcoustID rejected {path}: {reason}");
            (0.0, vec![])
        });
        sqlx::query("UPDATE files SET acoustid_score = $2, acoustid_release_groups = $3 WHERE id = $1").bind(id).bind(score).bind(groups).execute(db).await?;
    }
    match_files(db).await?;
    Ok(())
}

/// Tags read from one file; every field is None when missing or unreadable.
#[derive(Default, Debug, Clone)]
pub(crate) struct Tags {
    pub(crate) artist: Option<String>,
    pub(crate) album_artist: Option<String>,
    pub(crate) album: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) track: Option<i32>,
    pub(crate) disc: Option<i32>,
    pub(crate) year: Option<String>,
    pub(crate) mb_recording_id: Option<String>,
    pub(crate) mb_release_group_id: Option<String>,
    pub(crate) mb_artist_id: Option<Uuid>,
    /// Audio bitrate in kbps and bits per sample (lossless only), for telling qualities apart.
    pub(crate) bitrate: Option<i32>,
    pub(crate) bit_depth: Option<i32>,
    /// TRACKTOTAL / DISCTOTAL, for spotting incomplete albums without a tracklist.
    pub(crate) track_total: Option<i32>,
    pub(crate) disc_total: Option<i32>,
    /// All text `apply_one` would replace when it writes each of `TAG_KEYS`, several values joined with "; ".
    pub(crate) full: Vec<(&'static str, String)>,
}

pub(crate) fn read_tags(path: &std::path::Path) -> Tags {
    try_read_tags(path).unwrap_or_else(|e| {
        tracing::warn!("reading tags of {}: {e}", path.display());
        Tags::default()
    })
}

pub(crate) fn try_read_tags(path: &std::path::Path) -> anyhow::Result<Tags> {
    use lofty::prelude::*;
    let file = lofty::read_from_path(path)?;
    let props = file.properties();
    let bitrate = props.audio_bitrate().map(|b| b as i32);
    let bit_depth = props.bit_depth().map(i32::from);
    let Some(tag) = file.primary_tag().or_else(|| file.first_tag()) else { return Ok(Tags { bitrate, bit_depth, ..Tags::default() }) };
    let full = |(name, key)| {
        // Writing the date drops a year beside it.
        let year = tag.get_strings(ItemKey::Year).filter(|_| key == ItemKey::RecordingDate);
        let mut values: Vec<&str> = tag.get_strings(key).chain(year).map(str::trim).filter(|v| !v.is_empty()).collect();
        values.dedup();
        (name, values.join("; "))
    };
    let s = |k| tag.get_string(k).map(str::trim).filter(|v| !v.is_empty()).map(str::to_owned);
    Ok(Tags {
        artist: s(ItemKey::TrackArtist),
        album_artist: s(ItemKey::AlbumArtist),
        album: s(ItemKey::AlbumTitle),
        title: s(ItemKey::TrackTitle),
        track: tag.track().map(|n| n as i32),
        disc: tag.disk().map(|n| n as i32),
        track_total: tag.track_total().map(|n| n as i32),
        disc_total: tag.disk_total().map(|n| n as i32),
        year: s(ItemKey::RecordingDate).or_else(|| s(ItemKey::Year)).map(|d| d.chars().take(4).collect()),
        mb_recording_id: s(ItemKey::MusicBrainzRecordingId),
        mb_release_group_id: s(ItemKey::MusicBrainzReleaseGroupId),
        mb_artist_id: first_uuid(s(ItemKey::MusicBrainzReleaseArtistId)).or_else(|| first_uuid(s(ItemKey::MusicBrainzArtistId))),
        bitrate,
        bit_depth,
        full: TAG_KEYS.map(full).into(),
    })
}

/// The first ID of a tag that may hold several ("id1; id2", "id1/id2").
fn first_uuid(v: Option<String>) -> Option<Uuid> {
    Uuid::parse_str(v?.split(|c: char| !(c.is_ascii_hexdigit() || c == '-')).next()?).ok()
}

/// Scans every root folder: (files found, why folders were skipped). One that fails keeps its rows and doesn't
/// stop the others; an error only when all fail. One removed meanwhile doesn't count.
async fn scan_all(db: &PgPool) -> anyhow::Result<(usize, Vec<String>)> {
    let roots: Vec<(i64, String)> = sqlx::query_as("SELECT id, path FROM root_folders ORDER BY id").fetch_all(db).await?;
    let (mut found, mut failed, mut left) = (0, Vec::new(), 0);
    for (id, path) in &roots {
        let scanned = scan(db, *id, path.into()).await;
        if !sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM root_folders WHERE id = $1)").bind(id).fetch_one(db).await? {
            continue;
        }
        left += 1;
        match scanned {
            Ok(n) => found += n,
            Err(e) if roots.len() == 1 => return Err(e),
            Err(e) => {
                tracing::warn!("scanning {path}: {e:#}");
                failed.push(format!("{path}: {e:#}"));
            }
        }
    }
    anyhow::ensure!(failed.len() < left, "{}", failed.join("; "));
    Ok((found, failed))
}

/// Syncs the `files` table with the audio files and their tags under `root`, the folder of root folder `id`.
/// Fails when there are none but some were known, as when the drive isn't mounted: deleting the rows would lose
/// the user's review decisions. Saves nothing when the root folder was removed meanwhile.
// shortcut: re-reads every file's tags on each scan; skip files whose size/mtime are unchanged once libraries get large.
async fn scan(db: &PgPool, id: i64, root: std::path::PathBuf) -> anyhow::Result<usize> {
    let started: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT now()").fetch_one(db).await?;
    let (found, unread) = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        let unread = walk(&root, &mut out).with_context(|| format!("reading {}", root.display()))?;
        let found = out
            .into_iter()
            .map(|(p, size, fmt)| {
                let t = read_tags(p.as_ref());
                (p, size, fmt, t)
            })
            .collect::<Vec<_>>();
        anyhow::Ok((found, unread))
    })
    .await??;
    let n = found.len();
    if n == 0 {
        let known: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM files WHERE seen_at < $1 AND root_folder_of(path) = $2)")
            .bind(started)
            .bind(id)
            .fetch_one(db)
            .await?;
        anyhow::ensure!(
            !known,
            "no audio files found, but the library had some. Nothing was changed; check that the music folder is mounted and its path is right"
        );
    }
    let (mut path, mut size, mut format) = (Vec::with_capacity(n), Vec::with_capacity(n), Vec::with_capacity(n));
    let (mut artist, mut album_artist, mut album, mut title) = (vec![], vec![], vec![], vec![]);
    let (mut track, mut disc, mut year, mut rec, mut rg) = (vec![], vec![], vec![], vec![], vec![]);
    let (mut aid, mut bitrate, mut bit_depth, mut ttotal, mut dtotal) = (vec![], vec![], vec![], vec![], vec![]);
    for (p, sz, fmt, t) in found {
        path.push(p);
        size.push(sz);
        format.push(fmt);
        artist.push(t.artist);
        album_artist.push(t.album_artist);
        album.push(t.album);
        title.push(t.title);
        track.push(t.track);
        disc.push(t.disc);
        year.push(t.year);
        rec.push(t.mb_recording_id);
        rg.push(t.mb_release_group_id);
        aid.push(t.mb_artist_id);
        bitrate.push(t.bitrate);
        bit_depth.push(t.bit_depth);
        ttotal.push(t.track_total);
        dtotal.push(t.disc_total);
    }
    let mut tx = db.begin().await?;
    // Locked, so that the folder isn't removed before its files are saved.
    if sqlx::query("SELECT 1 FROM root_folders WHERE id = $1 FOR SHARE").bind(id).fetch_optional(&mut *tx).await?.is_none() {
        return Ok(0);
    }
    sqlx::query(
        "INSERT INTO files (path, size, format, artist, album_artist, album, title, track, disc, year, mb_recording_id, mb_release_group_id, mb_artist_id, bitrate, bit_depth, track_total, disc_total)
         SELECT * FROM UNNEST($1::text[], $2::bigint[], $3::text[], $4::text[], $5::text[], $6::text[], $7::text[],
                              $8::int[], $9::int[], $10::text[], $11::text[], $12::text[], $13::uuid[], $14::int[], $15::int[], $16::int[], $17::int[])
         ON CONFLICT (path) DO UPDATE SET size = EXCLUDED.size, format = EXCLUDED.format, artist = EXCLUDED.artist,
             album_artist = EXCLUDED.album_artist, album = EXCLUDED.album, title = EXCLUDED.title, track = EXCLUDED.track,
             disc = EXCLUDED.disc, year = EXCLUDED.year, mb_recording_id = EXCLUDED.mb_recording_id,
             mb_release_group_id = EXCLUDED.mb_release_group_id, mb_artist_id = EXCLUDED.mb_artist_id,
             bitrate = EXCLUDED.bitrate, bit_depth = EXCLUDED.bit_depth,
             track_total = EXCLUDED.track_total, disc_total = EXCLUDED.disc_total, seen_at = now()",
    )
    .bind(&path)
    .bind(&size)
    .bind(&format)
    .bind(&artist)
    .bind(&album_artist)
    .bind(&album)
    .bind(&title)
    .bind(&track)
    .bind(&disc)
    .bind(&year)
    .bind(&rec)
    .bind(&rg)
    .bind(&aid)
    .bind(&bitrate)
    .bind(&bit_depth)
    .bind(&ttotal)
    .bind(&dtotal)
    .execute(&mut *tx)
    .await?;
    // Every file seen above has a newer seen_at, and so do files imported while the folder was being read.
    // Files in folders that could not be read may still be there.
    sqlx::query(
        "DELETE FROM files WHERE seen_at < $1 AND root_folder_of(path) = $3
           AND NOT EXISTS (SELECT 1 FROM UNNEST($2::text[]) d WHERE starts_with(path, d || '/'))",
    )
    .bind(started)
    .bind(&unread)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    match_files(db).await?;
    Ok(n)
}

/// Folder under the library root where upgrades wait for confirmation.
pub(crate) const UPGRADES_DIR: &str = ".zuppa-upgrades";

/// Collects (path, size, format) of audio files. Unreadable subfolders are skipped with a warning and returned.
pub(crate) fn walk(dir: &std::path::Path, out: &mut Vec<(String, i64, String)>) -> std::io::Result<Vec<String>> {
    let mut unread = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            // Staged upgrades are not library files until the user replaces the old ones.
            if entry.file_name() == UPGRADES_DIR {
                continue;
            }
            match walk(&path, out) {
                Ok(more) => unread.extend(more),
                Err(e) => {
                    tracing::warn!("skipping {}: {e}", path.display());
                    unread.push(path.to_string_lossy().into_owned());
                }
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
    Ok(unread)
}

pub(crate) const DEFAULT_TEMPLATE: &str = "{artist}/{album} ({year})/{medium}/{artist} - {album} - {track} - {title}";

/// `{medium}` of a file on `disc` of an album with `discs` discs: like Lidarr, "CD 01" or "12 Vinyl 02"
/// for multi-disc albums, empty for single-disc ones. The format defaults to CD when MusicBrainz has none.
pub(crate) fn medium(discs: i32, format: Option<&str>, disc: i32) -> String {
    if discs <= 1 {
        return String::new();
    }
    format!("{} {disc:02}", format.unwrap_or("CD").replace('"', ""))
}

/// Values a rename template can use; `{disc}` and `{track}` are zero-padded to two digits.
pub(crate) struct PathFields<'a> {
    pub(crate) artist: &'a str,
    pub(crate) album: &'a str,
    pub(crate) year: &'a str,
    pub(crate) disc: i32,
    pub(crate) track: i32,
    pub(crate) title: &'a str,
    /// See [`medium`].
    pub(crate) medium: &'a str,
}

/// Replaces characters that file names can't have like Lidarr does (`Numb / Encore` → `Numb + Encore`),
/// except that `?` is dropped instead of becoming `!`.
fn clean_name(s: &str) -> String {
    s.replace(" : ", " - ")
        .replace(": ", " - ")
        .replace([':', '*'], "-")
        .replace(['/', '\\'], "+")
        .replace(|c: char| r#"?"<>|"#.contains(c) || c.is_control(), "")
}

/// Fills `template` and makes each path component safe: no path separators or reserved characters,
/// no leading/trailing dots or spaces, never empty. Unknown `{placeholders}` are kept as written.
/// A component left empty by an empty `{medium}` is dropped, so single-disc albums get no subfolder.
/// Empty `()`/`[]` left by an empty placeholder (`({year})` with no year) are removed with the space before them.
pub(crate) fn render_path(template: &str, f: &PathFields, ext: &str) -> String {
    let parts: Vec<String> = template
        .split('/')
        .filter_map(|part| {
            let filled = part
                .replace("{artist}", &clean_name(f.artist))
                .replace("{album}", &clean_name(f.album))
                .replace("{year}", f.year)
                .replace("{disc}", &format!("{:02}", f.disc))
                .replace("{track}", &format!("{:02}", f.track))
                .replace("{title}", &clean_name(f.title))
                .replace("{medium}", &clean_name(f.medium));
            // Again for characters typed in the template.
            let clean = clean_name(&filled).replace(" ()", "").replace(" []", "").replace("()", "").replace("[]", "");
            let clean = clean.trim_matches(|c: char| c == '.' || c.is_whitespace());
            if clean.is_empty() && part.contains("{medium}") && f.medium.is_empty() {
                return None;
            }
            Some(if clean.is_empty() { "_".to_owned() } else { clean.to_owned() })
        })
        .collect();
    format!("{}.{ext}", parts.join("/"))
}

const TITLE_MARK: &str = "ZUPPATITLEMARK";

/// For files without a title tag the title is the file name; strip what the template already
/// added around `{title}` (repeatedly, for names nested by earlier renames) so renaming is idempotent.
fn strip_rendered(marked: &str, ext: &str, stem: &str) -> String {
    let name = marked.rsplit('/').next().unwrap_or(marked);
    let name = name.strip_suffix(&format!(".{ext}")).unwrap_or(name);
    let Some((pre, post)) = name.split_once(TITLE_MARK) else { return stem.to_owned() };
    let mut s = stem;
    while let Some(t) = s.strip_prefix(pre).and_then(|t| t.strip_suffix(post)).filter(|t| !t.is_empty() && (!pre.is_empty() || !post.is_empty())) {
        s = t;
    }
    s.to_owned()
}

#[derive(sqlx::FromRow)]
struct PreviewFile {
    path: String,
    /// The root folder it goes to.
    root: String,
    format: String,
    title: Option<String>,
    track: Option<i32>,
    disc: Option<i32>,
    file_artist: Option<String>,
    file_album: Option<String>,
    artist: String,
    album: String,
    first_release_date: String,
    match_confidence: f32,
    discs: i32,
    disc_format: Option<String>,
}

/// One file whose path or tags would change.
pub(crate) struct PreviewRow {
    pub(crate) from: String,
    pub(crate) to: Option<String>,
    /// (tag, current, new)
    pub(crate) tags: Vec<(&'static str, String, String)>,
    pub(crate) confidence: f32,
}

#[derive(Template)]
#[template(path = "library_preview.html")]
struct PreviewPage {
    user: Option<User>,
    template: String,
    matched: usize,
    rows: Vec<PreviewRow>,
    last_apply: String,
    scope: Option<ScopeView>,
}

/// Limits the Review and Rename pages to one album, one artist or several; empty for the whole library.
#[derive(Deserialize, Default, Clone)]
pub(crate) struct Scope {
    album: Option<i64>,
    artist: Option<i64>,
    /// Comma-separated ids.
    artists: Option<String>,
    /// Rename also moves files to their artist's root folder; otherwise each stays in the one it is in.
    #[serde(default, rename = "move")]
    relocate: bool,
}

impl Scope {
    /// None for every artist. A list without a valid id is an empty one, never the whole library.
    fn artist_ids(&self) -> Option<Vec<i64>> {
        self.artist.map(|id| vec![id]).or_else(|| self.artists.as_deref().map(id_list))
    }
}

/// What a page is limited to, for its links.
struct ScopeView {
    /// "this album"
    only: &'static str,
    /// The album's or artist's page, or the list of artists.
    href: String,
    name: String,
    /// Keeps the scope in links to the Review and Rename pages.
    query: String,
}

async fn scope_view(db: &PgPool, scope: &Scope) -> Result<Option<ScopeView>, sqlx::Error> {
    if let Some(id) = scope.album {
        let (artist, album) = album_names(db, id).await?;
        return Ok(Some(ScopeView { only: "this album", href: format!("/albums/{id}"), name: format!("{artist} · {album}"), query: format!("?album={id}") }));
    }
    let Some(ids) = scope.artist_ids() else { return Ok(None) };
    if let [id] = ids[..] {
        let name = sqlx::query_scalar("SELECT name FROM artists WHERE id = $1").bind(id).fetch_one(db).await?;
        return Ok(Some(ScopeView { only: "this artist", href: format!("/artists/{id}"), name, query: format!("?artist={id}") }));
    }
    let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    let name = format!("{} selected artists", ids.len());
    Ok(Some(ScopeView { only: "the selected artists", href: "/artists".into(), name, query: format!("?artists={list}") }))
}

/// `scope_view` for the Rename page, whose links also keep whether files change root folder.
async fn rename_view(db: &PgPool, scope: &Scope) -> Result<Option<ScopeView>, sqlx::Error> {
    let mut view = scope_view(db, scope).await?;
    if let Some(v) = view.as_mut().filter(|_| scope.relocate) {
        v.query += "&move=true";
    }
    Ok(view)
}

/// Read-only: shows what renaming and retagging matched files would do; nothing is written.
async fn preview(user: User, State(s): State<AppState>, Query(only): Query<Scope>) -> Result<Response, AppError> {
    let scope = rename_view(&s.db, &only).await?;
    let (template, matched, rows) = plan(&s.db, only).await?;
    let last_apply = setting(&s.db, "library.last_apply").await?.unwrap_or_default();
    render(PreviewPage { user: Some(user), template, matched, rows, last_apply, scope })
}

/// Computes the preview, of the files in `scope`: (template, matched file count, files that would change).
pub(crate) async fn plan(db: &PgPool, scope: Scope) -> Result<(String, usize, Vec<PreviewRow>), sqlx::Error> {
    let s = db;
    // Only for picked artists or an album: the links of the whole library's page don't carry it.
    let relocate = scope.relocate && (scope.album.is_some() || scope.artist_ids().is_some());
    let template = setting(s, "library.rename_template").await?.unwrap_or_else(|| DEFAULT_TEMPLATE.into());
    let files: Vec<PreviewFile> = sqlx::query_as(
        "SELECT f.path, d.path AS root, f.format, f.title, f.track, f.disc, coalesce(f.album_artist, f.artist) AS file_artist,
                f.album AS file_album, a.name AS artist, r.title AS album, r.first_release_date, f.match_confidence,
                greatest((SELECT count(DISTINCT disc) FROM tracks t WHERE t.release_group_id = r.id),
                         (SELECT max(g.disc) FROM files g WHERE g.release_group_id = r.id), 1)::int AS discs,
                (SELECT t.format FROM tracks t WHERE t.release_group_id = r.id AND t.disc = coalesce(f.disc, 1) LIMIT 1) AS disc_format
         FROM files f JOIN release_groups r ON r.id = f.release_group_id JOIN artists a ON a.id = r.artist_id
         JOIN root_folders d ON d.id = CASE WHEN $4 THEN a.root_folder_id ELSE root_folder_of(f.path) END
         WHERE f.match_confidence >= $1 AND ($2::bigint IS NULL OR r.id = $2) AND ($3::bigint[] IS NULL OR a.id = ANY($3))
         ORDER BY a.sort_name, r.first_release_date, f.disc, f.track, f.path",
    )
    .bind(review_below(s).await?)
    .bind(scope.album)
    .bind(scope.artist_ids())
    .bind(relocate)
    .fetch_all(s)
    .await?;
    let matched = files.len();
    let rows = files
        .into_iter()
        .filter_map(|f| {
            let stem = std::path::Path::new(&f.path).file_stem().and_then(|s| s.to_str()).unwrap_or("").to_owned();
            let medium = medium(f.discs, f.disc_format.as_deref(), f.disc.unwrap_or(1));
            let fields = |title| PathFields {
                artist: &f.artist,
                album: &f.album,
                year: f.first_release_date.get(..4).unwrap_or(""),
                disc: f.disc.unwrap_or(1),
                track: f.track.unwrap_or(0),
                title,
                medium: &medium,
            };
            let title = match &f.title {
                Some(t) => t.clone(),
                None => strip_rendered(&render_path(&template, &fields(TITLE_MARK), &f.format), &f.format, &stem),
            };
            let rel = render_path(&template, &fields(&title), &f.format);
            let to = std::path::Path::new(&f.root).join(rel).to_string_lossy().into_owned();
            let mut tags = Vec::new();
            for (name, cur, new) in [("Album artist", &f.file_artist, &f.artist), ("Album", &f.file_album, &f.album)] {
                if cur.as_deref() != Some(new.as_str()) {
                    tags.push((name, cur.clone().unwrap_or_default(), new.clone()));
                }
            }
            let to = (to != f.path).then_some(to);
            (to.is_some() || !tags.is_empty()).then_some(PreviewRow { from: f.path, to, tags, confidence: f.match_confidence })
        })
        .collect();
    Ok((template, matched, rows))
}

/// Matches below this confidence (name matches, weak AcoustID hits) wait in the review queue
/// and are left out of renaming until the user confirms them.
pub(crate) const REVIEW_BELOW: &str = "library.review_below";

pub(crate) async fn review_below(db: &PgPool) -> Result<f32, sqlx::Error> {
    setting_num(db, REVIEW_BELOW, 0.9).await
}

#[derive(sqlx::FromRow)]
struct ReviewRow {
    id: i64,
    path: String,
    file_artist: Option<String>,
    file_album: Option<String>,
    title: Option<String>,
    /// None for unmatched files; then the artists are found by tag name or credited names, if added.
    release_group_id: Option<i64>,
    artist_ids: Vec<i64>,
    match_confidence: Option<f32>,
}

impl ReviewRow {
    /// Folder and album tag: files sharing both can be confirmed together. None without a tag, as loose songs aren't an album.
    fn group(&self) -> Option<(&str, &str)> {
        let folder = std::path::Path::new(&self.path).parent()?.to_str()?;
        Some((folder, self.file_album.as_deref().filter(|a| !a.trim().is_empty())?))
    }
}

/// The queued files that share the file's group, itself included.
fn review_group(rows: &[ReviewRow], file: i64) -> Vec<i64> {
    let group = rows.iter().find(|r| r.id == file).and_then(ReviewRow::group);
    rows.iter().filter(|r| group.is_some() && r.group() == group).map(|r| r.id).collect()
}

#[derive(Template)]
#[template(path = "library_review.html")]
struct ReviewPage {
    user: Option<User>,
    rows: Vec<ReviewRow>,
    /// (artist id, name) of every artist in `rows`, by name, for the picker's groups.
    artists: Vec<(i64, String)>,
    /// (artist id, release group id, "title (year)") for the album pickers.
    albums: Vec<(i64, i64, String)>,
    scope: Option<ScopeView>,
    profiles: Choices,
}

/// Files whose match is unsure or missing, waiting for a decision. An artist's include the unmatched ones credited to them.
async fn review_rows(db: &PgPool, scope: Scope) -> Result<Vec<ReviewRow>, sqlx::Error> {
    let below = review_below(db).await?;
    sqlx::query_as(concat!(
        "WITH names AS MATERIALIZED (",
        artist_keys!(),
        ")
         SELECT f.id, f.path, t.artist AS file_artist, f.album AS file_album, f.title,
                f.release_group_id, f.match_confidence,
                CASE WHEN a.id IS NOT NULL THEN ARRAY[a.id] ELSE coalesce(n.ids, '{}') END AS artist_ids
         FROM files f LEFT JOIN release_groups r ON r.id = f.release_group_id LEFT JOIN artists a ON a.id = r.artist_id
         -- OFFSET 0 keeps the names from being normalized again for every artist
         CROSS JOIN LATERAL (SELECT coalesce(f.album_artist, f.artist) AS artist, norm_name(coalesce(f.album_artist, f.artist)) AS whole,
                                    ARRAY(SELECT norm_name(c) FROM credit_names(coalesce(f.album_artist, f.artist)) c) AS parts OFFSET 0) t
         LEFT JOIN LATERAL (SELECT array_agg(x.id ORDER BY x.sort_name) AS ids, min(x.sort_name) AS sort_name FROM artists x
                            WHERE x.id IN (SELECT id FROM names WHERE key = t.whole)
                               -- a comma in the name (\"Earth, Wind & Fire\") is split by credit_names, so look for the whole name
                               OR (x.name LIKE '%,%' AND strpos(lower(t.artist), lower(x.name)) > 0)
                               OR (x.id IN (SELECT id FROM names WHERE key = ANY(t.parts))
                                   -- but not a piece of such a name found above (\"Earth\")
                                   AND NOT EXISTS (SELECT 1 FROM artists y WHERE y.name LIKE '%,%' AND strpos(lower(t.artist), lower(y.name)) > 0
                                                     AND norm_name(x.name) IN (SELECT norm_name(c) FROM credit_names(y.name) c)))
                           ) n ON f.release_group_id IS NULL
         WHERE ((f.release_group_id IS NOT NULL AND f.match_confidence < $1) OR (f.release_group_id IS NULL AND NOT f.ignored))
           AND ($2::bigint IS NULL OR f.release_group_id = $2)
           AND ($3::bigint[] IS NULL OR a.id = ANY($3) OR n.ids && $3)
         ORDER BY f.release_group_id IS NULL, coalesce(a.sort_name, n.sort_name), r.title, f.path"
    ))
    .bind(below)
    .bind(scope.album)
    .bind(scope.artist_ids())
    .fetch_all(db)
    .await
}

/// The review queue for MCP, 50 files at a time from `offset`.
pub(crate) async fn review_overview(db: &PgPool, offset: usize) -> Result<serde_json::Value, sqlx::Error> {
    let rows = review_rows(db, Scope::default()).await?;
    let found = rows.len();
    let page: Vec<ReviewRow> = rows.into_iter().skip(offset).take(50).collect();
    let artists: Vec<(i64, String)> = sqlx::query_as("SELECT id, name FROM artists WHERE id = ANY($1)")
        .bind(page.iter().flat_map(|r| r.artist_ids.iter().copied()).collect::<Vec<_>>())
        .fetch_all(db)
        .await?;
    let albums: Vec<(i64, String)> = sqlx::query_as("SELECT id, title FROM release_groups WHERE id = ANY($1)")
        .bind(page.iter().filter_map(|r| r.release_group_id).collect::<Vec<_>>())
        .fetch_all(db)
        .await?;
    let files: Vec<_> = page
        .iter()
        .map(|r| {
            let guess = r.release_group_id.map(|id| {
                let title = albums.iter().find(|a| a.0 == id).map(|a| &a.1);
                serde_json::json!({ "album_id": id, "title": title, "match_percent": r.match_confidence.map(|c| (c * 100.0).round() as i32) })
            });
            let artists: Vec<_> =
                artists.iter().filter(|a| r.artist_ids.contains(&a.0)).map(|a| serde_json::json!({ "artist_id": a.0, "name": a.1 })).collect();
            serde_json::json!({ "file_id": r.id, "path": r.path, "tags": { "artist": r.file_artist, "album": r.file_album, "title": r.title },
                                "guess": guess, "artists": artists })
        })
        .collect();
    Ok(serde_json::json!({ "found": found, "files": files }))
}

/// The Rename page's preview for MCP, 50 files at a time from `offset`.
pub(crate) async fn rename_overview(db: &PgPool, offset: usize) -> Result<serde_json::Value, sqlx::Error> {
    let (template, matched, rows) = plan(db, Scope::default()).await?;
    let files: Vec<_> = rows
        .iter()
        .skip(offset)
        .take(50)
        .map(|r| {
            let tags: Vec<_> = r.tags.iter().map(|(tag, now, new)| serde_json::json!({ "tag": tag, "now": now, "new": new })).collect();
            serde_json::json!({ "from": r.from, "to": r.to, "tag_changes": tags })
        })
        .collect();
    Ok(serde_json::json!({ "template": template, "matched_files": matched, "found": rows.len(), "files": files }))
}

pub(crate) async fn in_review(db: &PgPool, file: i64) -> Result<bool, sqlx::Error> {
    Ok(review_rows(db, Scope::default()).await?.iter().any(|r| r.id == file))
}

async fn review(user: User, State(s): State<AppState>, Query(only): Query<Scope>) -> Result<Response, AppError> {
    let scope = scope_view(&s.db, &only).await?;
    let rows = review_rows(&s.db, only).await?;
    let artist_ids: Vec<i64> = rows.iter().flat_map(|r| r.artist_ids.iter().copied()).collect();
    let artists = sqlx::query_as("SELECT id, name FROM artists WHERE id = ANY($1) ORDER BY sort_name").bind(&artist_ids).fetch_all(&s.db).await?;
    let albums = sqlx::query_as(
        "SELECT artist_id, id, title || coalesce(' (' || nullif(left(first_release_date, 4), '') || ')', '')
                || coalesce(' · ' || primary_type, '')
         FROM release_groups WHERE artist_id = ANY($1) ORDER BY first_release_date, title",
    )
    .bind(&artist_ids)
    .fetch_all(&s.db)
    .await?;
    render(ReviewPage { user: Some(user), rows, artists, albums, scope, profiles: Choices::load(&s.db).await? })
}

#[derive(Template)]
#[template(path = "review_artists.html")]
struct ReviewArtists {
    q: String,
    results: Vec<mb::Artist>,
    /// MusicBrainz ids of the results that are in Zuppa already.
    added: Vec<String>,
}

/// htmx fragment: official artists for the Review page's "Add the artist" dialog.
async fn review_artists(_: User, State(s): State<AppState>, Query(f): Query<SearchQuery>) -> Result<Response, AppError> {
    let q = f.q.trim().to_owned();
    if q.is_empty() {
        return Ok(image_error("Enter a name."));
    }
    let results = match metadata::search_artists(&s.db, &q).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("searching artists to add: {e:#}");
            return Ok(image_error("The search failed. Try again later."));
        }
    };
    let ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();
    let added = sqlx::query_scalar("SELECT mbid::text FROM artists WHERE mbid::text = ANY($1)").bind(ids).fetch_all(&s.db).await?;
    render(ReviewArtists { q, results, added })
}

#[derive(Deserialize)]
struct ReviewTag {
    /// The artist tag the search started from.
    #[serde(default)]
    tag: String,
}

/// Adds an artist picked on the Review page and goes back there.
async fn review_add_artist(
    _: User,
    State(s): State<AppState>,
    Query(only): Query<Scope>,
    Query(t): Query<ReviewTag>,
    Form(f): Form<AddForm>,
) -> Result<Response, AppError> {
    add_from_dialog(&s.db, &f).await?;
    // The official name may differ from the tag, which would keep it suggested (see `bulk_add`).
    sqlx::query("INSERT INTO ignored_artist_names SELECT norm_name($1) WHERE norm_name($1) <> '' ON CONFLICT DO NOTHING").bind(&t.tag).execute(&s.db).await?;
    let query = scope_view(&s.db, &only).await?.map(|v| v.query).unwrap_or_default();
    Ok(Redirect::to(&format!("/library/review{query}")).into_response())
}

#[derive(Deserialize)]
struct ReviewSearch {
    #[serde(default)]
    q: String,
    /// Artists the row's picker already lists, as comma-separated ids.
    #[serde(default)]
    not: String,
}

#[derive(Template)]
#[template(path = "review_albums.html")]
struct ReviewAlbums {
    /// The row lists albums of its own artists above these.
    others: bool,
    albums: Vec<external::Album>,
}

/// htmx fragment: albums of all other artists that match the search, for a row's album picker.
async fn review_albums(_: User, State(s): State<AppState>, Query(f): Query<ReviewSearch>) -> Result<Response, AppError> {
    let not = id_list(&f.not);
    render(ReviewAlbums { others: !not.is_empty(), albums: other_albums(&s.db, &f.q, &not).await? })
}

async fn other_albums(db: &PgPool, q: &str, not: &[i64]) -> Result<Vec<external::Album>, sqlx::Error> {
    if q.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut albums = external::every_album(db).await?;
    albums.retain(|a| !not.contains(&a.artist_id));
    Ok(external::search(q, albums))
}

#[derive(Deserialize)]
struct DecideForm {
    /// "accept" (with `album`), "accept_all" (the same for the file's whole group) or "skip".
    action: String,
    /// Empty while no album is picked, which an `Option<i64>` would refuse.
    #[serde(default)]
    album: String,
}

/// Records a review decision: the files' album, or None to skip them. It survives rescans (see `match_files`) and
/// touches no files. False if no such file or album exists.
pub(crate) async fn record_review(db: &PgPool, files: &[i64], album: Option<i64>) -> Result<bool, sqlx::Error> {
    let done = match album {
        Some(rg) => {
            sqlx::query(
                "UPDATE files SET manual_release_group_id = $2, release_group_id = $2, match_confidence = 1.0, ignored = false
                 WHERE id = ANY($1) AND EXISTS (SELECT 1 FROM release_groups WHERE id = $2)",
            )
            .bind(files)
            .bind(rg)
            .execute(db)
            .await?
        }
        None => {
            sqlx::query(
                "UPDATE files SET ignored = true, manual_release_group_id = NULL, release_group_id = NULL, match_confidence = NULL
                 WHERE id = ANY($1)",
            )
            .bind(files)
            .execute(db)
            .await?
        }
    };
    Ok(done.rows_affected() > 0)
}

/// Takes the other confirmed files off the page; the clicked row is swapped for what's left, nothing.
#[derive(Template)]
#[template(source = r#"{% for id in files %}<tr id="file-{{ id }}" hx-swap-oob="delete"></tr>{% endfor %}"#, ext = "html")]
struct ReviewDone {
    files: Vec<i64>,
}

async fn decide(
    _: User,
    headers: axum::http::HeaderMap,
    State(s): State<AppState>,
    Path(id): Path<i64>,
    Query(only): Query<Scope>,
    Form(f): Form<DecideForm>,
) -> Result<Response, AppError> {
    match (f.action.as_str(), f.album.parse().ok()) {
        ("accept", Some(rg)) => record_review(&s.db, &[id], Some(rg)).await?,
        ("accept_all", Some(rg)) => {
            let files = review_group(&review_rows(&s.db, only).await?, id);
            if !record_review(&s.db, &files, Some(rg)).await? {
                return Ok((axum::http::StatusCode::CONFLICT, "Nothing was saved: these files or the album changed. Reload the page.").into_response());
            }
            return render(ReviewDone { files: files.into_iter().filter(|f| *f != id).collect() });
        }
        ("skip", _) => record_review(&s.db, &[id], None).await?,
        _ => return Ok((axum::http::StatusCode::BAD_REQUEST, "unknown action").into_response()),
    };
    if headers.contains_key("hx-request") {
        return Ok(().into_response()); // htmx swaps the row out
    }
    Ok(Redirect::to("/library/review").into_response())
}

async fn apply(_: User, State(s): State<AppState>, Query(only): Query<Scope>) -> Result<Response, AppError> {
    let query = rename_view(&s.db, &only).await?.map(|v| v.query).unwrap_or_default();
    let db = s.db.clone();
    // Spawned so that leaving the page can't stop it between the files and the database.
    tokio::spawn(async move { apply_all(&db, only).await }).await??;
    Ok(Redirect::to(&format!("/library/preview{query}")).into_response())
}

/// Applies the preview the user just saw, recomputed server-side: writes tags, then moves the file
/// within the library. Never overwrites an existing file; failures are reported and skipped.
async fn apply_all(db: &PgPool, only: Scope) -> anyhow::Result<()> {
    let (_, _, rows) = plan(db, only).await?;
    let mut taken = std::collections::HashSet::new();
    let (mut ok, mut failed) = (0, Vec::new());
    for r in rows {
        let duplicate = r.to.as_ref().filter(|to| !taken.insert(to.to_string()));
        let (r, res) = match duplicate {
            Some(to) => {
                let e = anyhow::anyhow!("another file already goes to {to}");
                (r, Err(e))
            }
            None => {
                // Each time, as a drive can go away halfway through.
                let roots = mounted_roots(db).await?;
                tokio::task::spawn_blocking(move || {
                    let res = apply_one(&r, &roots);
                    (r, res)
                })
                .await?
            }
        };
        // Saved file by file, so a stop halfway loses at most one.
        let res = match res {
            Ok(()) => save_applied(db, &r).await.context("the file was changed, but saving that failed"),
            e => e,
        };
        match res {
            Ok(()) => ok += 1,
            Err(e) => {
                tracing::warn!("applying {}: {e:#}", r.from);
                failed.push(format!("{}: {e:#}", r.from));
            }
        }
    }
    let mut msg = format!("{ok} files updated at {}.", chrono::Local::now().format("%Y-%m-%d %H:%M"));
    if !failed.is_empty() {
        msg += &format!(" {} failed: {}", failed.len(), failed.join("; "));
    }
    set_setting(db, "library.last_apply", &msg).await?;
    if ok > 0 {
        crate::notify::library_changed(db);
    }
    Ok(())
}

/// Records what `apply_one` did to a file. Marks it as seen, so a scan that started before the move keeps the row.
async fn save_applied(db: &PgPool, r: &PreviewRow) -> Result<(), sqlx::Error> {
    let tag = |k: &str| r.tags.iter().find(|t| t.0 == k).map(|t| t.2.clone());
    sqlx::query("UPDATE files SET path = $2, album_artist = coalesce($3, album_artist), album = coalesce($4, album), seen_at = now() WHERE path = $1")
        .bind(&r.from)
        .bind(r.to.as_ref().unwrap_or(&r.from))
        .bind(tag("Album artist"))
        .bind(tag("Album"))
        .execute(db)
        .await?;
    Ok(())
}

/// `roots` are the root folders, one of which must hold `r.to`.
pub(crate) fn apply_one(r: &PreviewRow, roots: &[String]) -> anyhow::Result<()> {
    use lofty::{prelude::*, tag::Tag};
    // One at a time, as writes in the same folder share the name of their temporary file.
    static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let from = std::path::Path::new(&r.from);
    if let Some(to) = &r.to {
        anyhow::ensure!(!std::path::Path::new(to).exists(), "{to} already exists");
        root_there(roots, to.as_ref())?;
    }
    if !r.tags.is_empty() {
        let tags: Vec<_> = r.tags.iter().map(|(name, _, new)| Ok((tag_key(name)?, new))).collect::<anyhow::Result<_>>()?;
        let mut tf = lofty::read_from_path(from).context("reading tags")?;
        if tf.primary_tag().is_none() {
            let kind = tf.primary_tag_type();
            // Start from what the file already has (e.g. only ID3v1), as the new primary tag hides it.
            let tag = match tf.first_tag() {
                Some(old) => {
                    // ID3v1 has only a bare year, which re_map drops for ID3v2: carry it over as the date.
                    let date_missing = old.get_string(ItemKey::RecordingDate).is_none();
                    let year = old.get_string(ItemKey::Year).filter(|_| date_missing).map(str::to_owned);
                    let mut tag = old.clone();
                    tag.re_map(kind);
                    if let Some(year) = year {
                        tag.insert_text(ItemKey::RecordingDate, year);
                    }
                    tag
                }
                None => Tag::new(kind),
            };
            tf.insert_tag(tag);
        }
        let tag = tf.primary_tag_mut().context("no tag")?;
        for (key, new) in tags {
            // APE and Vorbis can hold a year beside the date; drop it so the two can't disagree.
            if key == ItemKey::RecordingDate {
                tag.remove_key(ItemKey::Year);
            }
            tag.insert_text(key, new.clone());
        }
        // Some files carry COMM/USLT frames with a NUL language; lofty reads them but refuses to write them (#45).
        let ok = |i: &lofty::tag::TagItem| i.lang().iter().all(u8::is_ascii_alphabetic);
        let bad: Vec<_> = tag.items().filter(|i| !ok(i)).cloned().collect();
        tag.retain(|i| ok(i));
        for mut i in bad {
            i.set_lang(lofty::tag::items::UNKNOWN_LANGUAGE);
            tag.push(i);
        }
        save_swapped(&tf, from)?;
    }
    if let Some(to) = &r.to {
        let to = std::path::Path::new(to);
        let dir = to.parent().context("no parent folder")?;
        create_folder(roots, dir)?;
        match std::fs::rename(from, to) {
            Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => copy_over(from, to).context("moving to another disk")?,
            r => r.context("moving")?,
        }
    }
    Ok(())
}

/// Moves a file to another disk: `from` is only deleted once the copy is on that disk and reads back the same.
fn copy_over(from: &std::path::Path, to: &std::path::Path) -> anyhow::Result<()> {
    // Without an extension, so a scan skips it.
    let tmp = to.with_file_name(".zuppa-move");
    // One left by a crash may be a hardlink to a song moved before, which the copy would overwrite.
    match std::fs::remove_file(&tmp) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e).with_context(|| format!("deleting {}", tmp.display())),
        _ => {}
    }
    let res = (|| {
        std::fs::copy(from, &tmp)?;
        let copy = std::fs::File::open(&tmp)?;
        copy.set_modified(from.metadata()?.modified()?)?;
        copy.sync_all()?;
        anyhow::ensure!(same_content(from, &tmp)?, "the copy differs from the file");
        // Unlike a rename, fails when something took the name meanwhile.
        match std::fs::hard_link(&tmp, to) {
            // Some file systems have no hardlinks (exFAT, many network shares).
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => rename_new(&tmp, to)?,
            r => r?,
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(&tmp);
    res?;
    std::fs::remove_file(from).with_context(|| format!("copied to {}, but deleting the original failed", to.display()))
}

/// Renames a file unless something, even a dangling symlink, has the new name.
fn rename_new(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    match to.symlink_metadata() {
        // shortcut: a file created between this check and the rename is overwritten, use renameat2(RENAME_NOREPLACE) if that matters.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::fs::rename(from, to),
        Err(e) => Err(e),
        Ok(_) => Err(std::io::ErrorKind::AlreadyExists.into()),
    }
}

fn same_content(a: &std::path::Path, b: &std::path::Path) -> std::io::Result<bool> {
    use std::io::{BufRead, BufReader};
    let (mut a, mut b) = (BufReader::new(std::fs::File::open(a)?), BufReader::new(std::fs::File::open(b)?));
    loop {
        let (x, y) = (a.fill_buf()?, b.fill_buf()?);
        let n = x.len().min(y.len());
        if x[..n] != y[..n] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(x.is_empty() && y.is_empty());
        }
        a.consume(n);
        b.consume(n);
    }
}

/// The tags `apply_one` can write.
const TAG_KEYS: [(&str, lofty::tag::ItemKey); 9] = {
    use lofty::tag::ItemKey;
    [
        ("Title", ItemKey::TrackTitle),
        ("Artist", ItemKey::TrackArtist),
        ("Album artist", ItemKey::AlbumArtist),
        ("Album", ItemKey::AlbumTitle),
        ("Track", ItemKey::TrackNumber),
        ("Disc", ItemKey::DiscNumber),
        ("Year", ItemKey::RecordingDate),
        ("Recording ID", ItemKey::MusicBrainzRecordingId),
        ("Release group ID", ItemKey::MusicBrainzReleaseGroupId),
    ]
};

fn tag_key(name: &str) -> anyhow::Result<lofty::tag::ItemKey> {
    TAG_KEYS.iter().find(|(n, _)| *n == name).map(|(_, key)| *key).with_context(|| format!("unknown tag {name}"))
}

/// Saves the tags to a copy beside `path` and swaps it in once it is on disk and reads back whole. So a failure or
/// a crash leaves the song as it was, and a hardlinked copy (e.g. a seeding torrent's) never changes.
fn save_swapped(tf: &lofty::file::TaggedFile, path: &std::path::Path) -> anyhow::Result<()> {
    use lofty::{config::WriteOptions, prelude::*, probe::Probe};
    use std::os::unix::fs::{MetadataExt, chown};
    // Short, as the song's name may already have the longest length, and without an extension, so scans skip it.
    let tmp = &path.with_file_name(".zuppa-tmp");
    // A crash can leave one, which may be read-only.
    let _ = std::fs::remove_file(tmp);
    let res = (|| {
        std::fs::copy(path, tmp).context("copying the song")?;
        // The mode came along. Owner and group are best effort: only root may set any.
        let old = std::fs::metadata(path)?;
        let _ = chown(tmp, None, Some(old.gid()));
        let _ = chown(tmp, Some(old.uid()), None);
        if tf.file_type() == lofty::file::FileType::Mpeg {
            strip_leading_padding(tmp)?;
        }
        tf.save_to_path(tmp, WriteOptions::default()).context("writing tags")?;
        std::fs::File::open(tmp)?.sync_all().context("writing to disk")?;
        // lofty's Ogg writer silently drops everything after a page it can't parse.
        let saved =
            Probe::open(tmp).and_then(|p| p.set_file_type(tf.file_type()).read()).context("The song was left as it was: it can't be read with the new tags")?;
        anyhow::ensure!(
            saved.properties().duration() + std::time::Duration::from_secs(1) >= tf.properties().duration(),
            "The song was left as it was: saving its tags would cut off part of the audio"
        );
        std::fs::rename(tmp, path).context("replacing the song")
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    res
}

/// Drops NUL bytes before an MP3's first frame: lofty sniffs the content when writing and can't tell the format otherwise.
fn strip_leading_padding(path: &std::path::Path) -> anyhow::Result<()> {
    let data = std::fs::read(path).context("reading file")?;
    let n = data.iter().take_while(|b| **b == 0).count();
    if n > 0 && n < data.len() {
        std::fs::write(path, &data[n..]).context("removing padding")?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct TemplateForm {
    template: String,
}

async fn save_template(_: User, State(s): State<AppState>, Form(f): Form<TemplateForm>) -> Result<Response, AppError> {
    let t = f.template.trim().trim_matches('/');
    set_setting(&s.db, "library.rename_template", if t.is_empty() { DEFAULT_TEMPLATE } else { t }).await?;
    Ok(Redirect::to("/library/preview").into_response())
}

#[cfg(test)]
pub(crate) mod tests {
    #[test]
    fn library_polls_only_the_scan_status() {
        use askama::Template;
        let scan = |scanning| super::ScanStatus { last_scan: "Done.".into(), scanning, formats: vec![], tagged: (1, 1, 1, 1) };
        let page = |scanning| super::LibraryPage { user: None, paths: vec!["/m".into()], scan: scan(scanning), suggestions: 1 }.render().unwrap();
        let polled = scan(true).render().unwrap();
        assert!(polled.starts_with(r#"<div class="block" hx-get="/library/scan" hx-trigger="every 3s" hx-swap="outerHTML">"#));
        // Swapping the suggestions would reset the user's choices and repeat slow lookups.
        assert!(!polled.contains("/library/suggestions"));
        let busy = page(true);
        assert!(busy.contains(&polled) && busy.contains("/library/suggestions"));
        assert_eq!(busy.matches("every 3s").count(), 1);
        assert!(!page(false).contains("every 3s"));
    }

    #[tokio::test]
    async fn detached_work_outlives_its_caller() {
        let (go, wait) = tokio::sync::oneshot::channel::<()>();
        let (done, finished) = tokio::sync::oneshot::channel();
        let work = super::detached(async move {
            wait.await?;
            let _ = done.send(());
            Ok(())
        });
        // The timeout drops the caller, like a closed connection drops its handler.
        assert!(tokio::time::timeout(std::time::Duration::from_millis(20), work).await.is_err());
        go.send(()).expect("work was cancelled");
        finished.await.expect("work did not finish");
    }

    #[test]
    fn album_filter_chips() {
        let cats = |monitored, files, date: &str| {
            let a = super::AlbumRow {
                id: 1,
                mbid: String::new(),
                title: String::new(),
                primary_type: "Album".into(),
                secondary_types: Vec::new(),
                first_release_date: date.into(),
                monitored,
                custom: false,
                files,
            };
            a.cats("2026-12-22")
        };
        assert_eq!(cats(true, 0, "2026-12-22"), "monitored|missing");
        assert_eq!(cats(true, 0, "2026"), "monitored|missing");
        assert_eq!(cats(true, 0, "2026-12-23"), "monitored");
        assert_eq!(cats(true, 0, "2027"), "monitored");
        assert_eq!(cats(true, 0, ""), "monitored");
        assert_eq!(cats(true, 3, "2020"), "monitored|files");
        assert_eq!(cats(false, 0, "2020"), "unmonitored");
        // "unmonitored" must not count as "monitored".
        let kinds = [("monitored", "M"), ("missing", "X")];
        assert_eq!(super::chips(&kinds, ["monitored|missing", "unmonitored"].into_iter()), [("monitored", "M", 1), ("missing", "X", 1)]);
    }

    #[test]
    fn tag_check_by_totals() {
        use crate::library::{TagCheck, tag_check};
        let full = [(Some(1), Some(2), None), (Some(1), Some(2), None)];
        assert_eq!(tag_check(&full), TagCheck::Complete);
        assert_eq!(tag_check(&full[..1]), TagCheck::Short(1, 2));
        assert_eq!(tag_check(&[(Some(1), Some(2), None), (None, None, None)]), TagCheck::Unknown);
        // Disc 2 of 2 missing entirely.
        assert_eq!(tag_check(&[(Some(1), Some(1), Some(2))]), TagCheck::Short(1, 2));
        // More files than announced (bonus tracks) is not short.
        assert_eq!(tag_check(&[(None, Some(1), None), (None, Some(1), None)]), TagCheck::Complete);
    }

    #[test]
    fn pick_monitored_options() {
        use super::pick_monitored;
        let a = |id, t: &str, d: &str, f| (id, t.to_owned(), d.to_owned(), f);
        let albums = [
            a(1, "Album", "2019-05", true),
            a(2, "Album", "2019", false),
            a(3, "Single", "2018", false),
            a(4, "Album", "2024-01-01", true),
            a(5, "Album", "2027", false),
            a(6, "Album", "", false),
            a(7, "Album", "2024-01-01", false),
        ];
        let today = "2026-12-21";
        let p = |o| pick_monitored(o, &albums, today);
        assert_eq!(p("all").len(), 7);
        assert_eq!(p("none"), Vec::<i64>::new());
        assert_eq!(p("future"), [5, 6]);
        assert_eq!(p("missing"), [2, 3, 5, 6, 7]);
        assert_eq!(p("existing"), [1, 4]);
        // Year-only 2019 sorts first; the single from 2018 is not an album.
        assert_eq!(p("first"), [2]);
        // 2027 is not out yet; the 2024 tie goes to the lowest id.
        assert_eq!(p("latest"), [4]);
        assert_eq!(pick_monitored("first", &[], today), Vec::<i64>::new());
    }

    #[test]
    fn current_option_matches_monitored() {
        use super::current_option;
        let a = |id, d: &str, f| (id, "Album".to_owned(), d.to_owned(), f);
        let albums = [a(1, "2019", true), a(2, "2020", false), a(3, "2021", true), a(4, "2027", false)];
        let c = |ids: &[i64]| current_option(ids, &albums, "2026-12-21");
        assert_eq!(c(&[]), "none");
        // Any order.
        assert_eq!(c(&[4, 1, 3, 2]), "all");
        assert_eq!(c(&[4]), "future");
        assert_eq!(c(&[2, 4]), "missing");
        assert_eq!(c(&[1, 3]), "existing");
        assert_eq!(c(&[1]), "first");
        assert_eq!(c(&[3]), "latest");
        // Picked by hand, or a monitored album (9) the metadata profile leaves out.
        assert_eq!(c(&[1, 2]), "");
        assert_eq!(c(&[1, 2, 3, 4, 9]), "");
    }

    #[test]
    fn first_uuid_takes_the_first_id() {
        let id = "b10bbbfc-cf9e-42e0-be17-e2c3e1d2600d";
        assert_eq!(super::first_uuid(Some(format!("{id}; 0383dadf-2a4e-4d10-a46a-e9e041da8eb3"))).map(|u| u.to_string()), Some(id.into()));
        assert_eq!(super::first_uuid(Some(format!("{id}/x"))).map(|u| u.to_string()), Some(id.into()));
        assert_eq!(super::first_uuid(Some("nope".into())), None);
        assert_eq!(super::first_uuid(None), None);
    }

    #[test]
    fn resolve_needs_one_exact_key() {
        use super::{mb::Artist, resolve};
        let a = |id: &str, key: &str| {
            (
                key.to_string(),
                Artist {
                    id: id.into(),
                    name: key.into(),
                    sort_name: key.into(),
                    disambiguation: String::new(),
                    country: None,
                    aliases: Vec::new(),
                    image: None,
                },
            )
        };
        let (c, g) = resolve("acdc", vec![a("1", "acdctribute"), a("2", "acdc")]);
        assert_eq!((c.map(|x| x.id), g.is_none()), (Some("2".into()), true));
        let (c, g) = resolve("nirvana", vec![a("1", "nirvana"), a("2", "nirvana")]);
        assert!(c.is_none() && g.unwrap().id == "1");
        let (c, g) = resolve("beatles", vec![a("1", "thebeatles")]);
        assert!(c.is_none() && g.unwrap().id == "1");
        assert_eq!(resolve("x", vec![]).1.map(|a| a.id), None);
    }

    #[test]
    fn merge_tracks_pairs_by_recording_then_position() {
        use super::{TrackFile, mb::Track};
        let t = |n: i32, rec: &str| Track {
            disc: 1,
            position: n,
            title: format!("t{n}"),
            recording_id: rec.into(),
            length_ms: (n == 2).then_some(61_400),
            format: None,
        };
        let f = |n: Option<i32>, rec: Option<&str>, p: &str| TrackFile {
            id: 0,
            release_group_id: None,
            disc: None,
            track: n,
            title: None,
            format: "flac".into(),
            path: p.into(),
            mb_recording_id: rec.map(Into::into),
            duration: Some(200),
        };
        let rows = super::merge_tracks(
            vec![t(1, "a"), t(2, "b"), t(3, "c")],
            vec![f(Some(9), Some("b"), "by-rec"), f(Some(3), None, "by-pos"), f(None, None, "extra")],
        );
        let paths: Vec<_> = rows.iter().map(|r| r.file.as_ref().map(|f| f.1.as_str())).collect();
        assert_eq!(paths, [None, Some("by-rec"), Some("by-pos"), Some("extra")]);
        // MusicBrainz length wins; else the file's; none for a missing track without one.
        let lengths: Vec<_> = rows.iter().map(|r| r.length()).collect();
        assert_eq!(lengths, ["", "1:01", "3:20", "3:20"]);
    }

    #[test]
    fn strip_rendered_is_idempotent() {
        use super::strip_rendered;
        let m = "A/B (2003)/A - B - 00 - ZUPPATITLEMARK.mp3";
        assert_eq!(strip_rendered(m, "mp3", "A - B - 00 - A - B - 00 - Song"), "Song");
        assert_eq!(strip_rendered(m, "mp3", "Song"), "Song");
    }

    #[test]
    fn render_path_fills_and_sanitizes() {
        let f = super::PathFields { artist: "AC/DC", album: "...Baby?", year: "1999", disc: 1, track: 3, title: "A: B ", medium: "" };
        // Single disc: no `{medium}` folder and no doubled slash.
        assert_eq!(super::render_path(super::DEFAULT_TEMPLATE, &f, "flac"), "AC+DC/Baby (1999)/AC+DC - ...Baby - 03 - A - B.flac");
        assert_eq!(super::render_path("{album}/../{title}", &f, "mp3"), "Baby/_/A - B.mp3");
        let m = super::medium(2, Some("12\" Vinyl"), 1);
        let f = super::PathFields { medium: &m, ..f };
        assert_eq!(super::render_path(super::DEFAULT_TEMPLATE, &f, "mp3"), "AC+DC/Baby (1999)/12 Vinyl 01/AC+DC - ...Baby - 03 - A - B.mp3");
        assert_eq!(super::medium(3, None, 2), "CD 02");
        let f = super::PathFields { year: "", ..f };
        assert_eq!(super::render_path("{album} ({year})/[{year}] {title}", &f, "mp3"), "Baby/A - B.mp3");
        assert_eq!(super::medium(1, Some("CD"), 1), "");
        for (title, name) in [
            ("The Hunting Party: Acapellas + Instrumentals", "The Hunting Party - Acapellas + Instrumentals"),
            ("Foo : Bar", "Foo - Bar"),
            ("4:44", "4-44"),
            ("Numb / Encore", "Numb + Encore"),
            ("a\\b", "a+b"),
            ("Sh*t Blvd", "Sh-t Blvd"),
            ("Am I Evil?", "Am I Evil"),
            ("A6 (Meteora|20 demo)", "A6 (Meteora20 demo)"),
            ("\"<Hi>\"\n", "Hi"),
            ("Song (?)", "Song"),
            ("?", "_"),
        ] {
            let f = super::PathFields { title, ..f };
            assert_eq!(super::render_path("{title}", &f, "mp3"), format!("{name}.mp3"));
        }
    }

    #[test]
    fn walk_finds_audio_only() {
        let root = std::env::temp_dir().join(format!("zuppa-walk-{}", std::process::id()));
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/1.FLAC"), b"x").unwrap();
        std::fs::write(root.join("a/cover.jpg"), b"x").unwrap();
        std::fs::write(root.join("a/.zuppa-tmp"), b"x").unwrap();
        std::fs::write(root.join("2.mp3"), b"xy").unwrap();
        let mut out = Vec::new();
        super::walk(&root, &mut out).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        out.sort();
        assert_eq!(out.len(), 2);
        assert!(out[0].0.ends_with("2.mp3") && out[0].1 == 2 && out[0].2 == "mp3");
        assert_eq!(out[1].2, "flac");
    }

    /// Writes an ID3v2 tag into a minimal WAV, then reads it back.
    #[test]
    fn read_tags_from_wav() {
        use lofty::{
            config::WriteOptions,
            prelude::*,
            tag::{Tag, TagType},
        };
        let p = std::env::temp_dir().join(format!("zuppa-tags-{}.wav", std::process::id()));
        write_wav(&p);

        let mut tag = Tag::new(TagType::Id3v2);
        tag.insert_text(ItemKey::TrackArtist, "Artist".into());
        tag.insert_text(ItemKey::AlbumTitle, "Album".into());
        tag.insert_text(ItemKey::TrackTitle, "  Song ".into());
        tag.insert_text(ItemKey::RecordingDate, "1999-05-01".into());
        tag.set_track(3);
        tag.save_to_path(&p, WriteOptions::default()).unwrap();

        let t = super::read_tags(&p);
        std::fs::remove_file(&p).unwrap();
        assert_eq!(t.artist.as_deref(), Some("Artist"));
        assert_eq!(t.album.as_deref(), Some("Album"));
        assert_eq!(t.title.as_deref(), Some("Song"));
        assert_eq!(t.year.as_deref(), Some("1999"));
        assert_eq!(t.track, Some(3));
        assert_eq!(t.album_artist, None);
    }

    /// MP3s with NUL padding before the first frame read fine but failed to save ("no format could be determined").
    #[test]
    fn apply_one_tags_padded_mp3() {
        let p = std::env::temp_dir().join(format!("zuppa-pad-{}.mp3", std::process::id()));
        let mut data = vec![0u8; 1024];
        for _ in 0..10 {
            // MPEG-1 Layer III, 128 kbps, 44.1 kHz: 417-byte frames.
            data.extend([0xFF, 0xFB, 0x90, 0x64]);
            data.extend([0u8; 413]);
        }
        std::fs::write(&p, &data).unwrap();
        let r = super::PreviewRow { from: p.to_string_lossy().into(), to: None, tags: vec![("Album", String::new(), "New".into())], confidence: 1.0 };
        let res = super::apply_one(&r, &[]);
        let album = lofty::read_from_path(&p).ok().and_then(|f| {
            use lofty::prelude::*;
            f.primary_tag().and_then(|t| t.album().map(|a| a.to_string()))
        });
        std::fs::remove_file(&p).unwrap();
        res.unwrap();
        assert_eq!(album.as_deref(), Some("New"));
    }

    #[test]
    fn apply_one_retags_and_moves() {
        let dir = std::env::temp_dir().join(format!("zuppa-apply-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let from = dir.join("x.wav");
        write_wav(&from);
        let to = dir.join("A/B/01 x.wav");
        let row = super::PreviewRow {
            from: from.to_str().unwrap().into(),
            to: Some(to.to_str().unwrap().into()),
            tags: vec![("Album", String::new(), "B".into()), ("Album artist", String::new(), "A".into())],
            confidence: 1.0,
        };
        let roots = [dir.to_str().unwrap().to_owned()];
        super::apply_one(&row, &roots).unwrap();
        assert!(!from.exists());
        let t = super::read_tags(&to);
        // existing target is never overwritten
        write_wav(&from);
        assert!(super::apply_one(&row, &roots).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(t.album.as_deref(), Some("B"));
        assert_eq!(t.album_artist.as_deref(), Some("A"));
    }

    /// A drive that isn't mounted: its root folder must not come back on the system disk.
    #[test]
    fn apply_one_needs_the_root_folder() {
        let dir = std::env::temp_dir().join(format!("zuppa-unplugged-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (from, root) = (dir.join("x.wav"), dir.join("drive"));
        write_wav(&from);
        let before = std::fs::read(&from).unwrap();
        let row = super::PreviewRow {
            from: from.to_str().unwrap().into(),
            to: Some(root.join("A/x.wav").to_str().unwrap().into()),
            tags: vec![("Album", String::new(), "B".into())],
            confidence: 1.0,
        };
        let res = super::apply_one(&row, &[root.to_str().unwrap().to_owned()]);
        let (created, after) = (root.exists(), std::fs::read(&from).ok());
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(res.is_err_and(|e| e.to_string().contains("is missing")));
        assert!(!created);
        assert_eq!(after, Some(before), "the song is left alone, tags too");
    }

    #[test]
    fn apply_one_writes_every_tag() {
        use lofty::{config::WriteOptions, file::TaggedFileExt, prelude::*, tag::Tag};
        const REC: &str = "8f3471b5-7e6a-48da-86a9-c1c07a0f47ae";
        const RG: &str = "48117b90-a16e-34ca-a514-19c702df1158";
        let dir = std::env::temp_dir().join(format!("zuppa-every-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cases: [(&str, WriteFixture); 3] = [("x.flac", write_flac), ("x.mp3", write_mp3), ("x.wav", write_wav)];
        for (name, write) in cases {
            let p = dir.join(name);
            write(&p);
            let mut tf = lofty::read_from_path(&p).unwrap();
            let mut tag = Tag::new(tf.primary_tag_type());
            tag.insert_text(ItemKey::Genre, "Pop".into());
            tag.insert_text(ItemKey::TrackTotal, "9".into());
            tag.insert_text(ItemKey::Year, "1990".into());
            tf.insert_tag(tag);
            tf.save_to_path(&p, WriteOptions::default()).unwrap();

            let new = [
                ("Title", "Digital Love"),
                ("Artist", "Daft Punk"),
                ("Album artist", "Daft Punk"),
                ("Album", "Discovery"),
                ("Track", "3"),
                ("Disc", "1"),
                ("Year", "2001"),
                ("Recording ID", REC),
                ("Release group ID", RG),
            ];
            let tags = new.map(|(k, v)| (k, String::new(), v.to_string())).to_vec();
            super::apply_one(&super::PreviewRow { from: p.to_str().unwrap().into(), to: None, tags, confidence: 1.0 }, &[]).unwrap();

            let t = super::read_tags(&p);
            assert_eq!((t.title.as_deref(), t.artist.as_deref()), (Some("Digital Love"), Some("Daft Punk")), "{name}");
            assert_eq!((t.album.as_deref(), t.album_artist.as_deref()), (Some("Discovery"), Some("Daft Punk")), "{name}");
            assert_eq!((t.track, t.disc, t.year.as_deref()), (Some(3), Some(1), Some("2001")), "{name}");
            assert_eq!(t.mb_recording_id.as_deref(), Some(REC), "{name}");
            assert_eq!(t.mb_release_group_id.as_deref(), Some(RG), "{name}");
            assert_eq!(t.track_total, Some(9), "{name}");
            let tf = lofty::read_from_path(&p).unwrap();
            let tag = tf.primary_tag().unwrap();
            assert_eq!(tag.get_string(ItemKey::Genre), Some("Pop"), "{name}");
            assert_eq!(tag.get_string(ItemKey::Year), None, "{name}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn apply_one_rejects_unknown_tags() {
        let p = std::env::temp_dir().join(format!("zuppa-mood-{}.mp3", std::process::id()));
        write_mp3(&p);
        let before = std::fs::read(&p).unwrap();
        let tags = vec![("Mood", String::new(), "Happy".into())];
        let res = super::apply_one(&super::PreviewRow { from: p.to_str().unwrap().into(), to: None, tags, confidence: 1.0 }, &[]);
        let after = std::fs::read(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        assert!(res.is_err());
        assert_eq!(before, after);
    }

    /// The temporary file must fit beside the longest possible name, also when a crash left one behind.
    #[test]
    fn apply_one_tags_the_longest_file_name() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("zuppa-long-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(format!("{}.mp3", "x".repeat(251)));
        write_mp3(&p);
        let leftover = dir.join(".zuppa-tmp");
        std::fs::write(&leftover, [1; 9000]).unwrap();
        std::fs::set_permissions(&leftover, std::fs::Permissions::from_mode(0o444)).unwrap();
        let tags = vec![("Title", String::new(), "New".into())];
        let res = super::apply_one(&super::PreviewRow { from: p.to_str().unwrap().into(), to: None, tags, confidence: 1.0 }, &[]);
        let title = super::read_tags(&p).title;
        let files = std::fs::read_dir(&dir).unwrap().count();
        std::fs::remove_dir_all(&dir).unwrap();
        res.unwrap();
        assert_eq!((title.as_deref(), files), (Some("New"), 1));
    }

    /// A file tagged only in a secondary format keeps what it had once the primary tag is created.
    #[test]
    fn apply_one_keeps_tags_of_id3v1_only_mp3() {
        use lofty::{file::TaggedFileExt, prelude::*};
        let p = std::env::temp_dir().join(format!("zuppa-v1-{}.mp3", std::process::id()));
        write_mp3(&p);
        let field = |v: &str, len: usize| {
            let mut b = v.as_bytes().to_vec();
            b.resize(len, 0);
            b
        };
        let mut data = std::fs::read(&p).unwrap();
        data.extend(b"TAG");
        data.extend(field("Old title", 30));
        data.extend(field("Daft Punk", 30));
        data.extend(field("Discovery", 30));
        data.extend(b"2001");
        data.extend(field("hello", 28));
        data.extend([0, 3, 13]); // ID3v1.1 track marker, track, genre Pop
        std::fs::write(&p, data).unwrap();

        let tags = vec![("Title", String::new(), "Digital Love".into())];
        super::apply_one(&super::PreviewRow { from: p.to_str().unwrap().into(), to: None, tags, confidence: 1.0 }, &[]).unwrap();

        let t = super::read_tags(&p);
        let f = lofty::read_from_path(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        assert_eq!((t.title.as_deref(), t.artist.as_deref(), t.album.as_deref()), (Some("Digital Love"), Some("Daft Punk"), Some("Discovery")));
        assert_eq!((t.track, t.year.as_deref()), (Some(3), Some("2001")));
        let tag = f.primary_tag().unwrap();
        assert_eq!((tag.genre().as_deref(), tag.comment().as_deref()), (Some("Pop"), Some("hello")));
    }

    /// Opus with five one-second audio pages and `junk` before the third; lofty's writer drops all that follows junk.
    fn write_opus(p: &std::path::Path, junk: &[u8]) {
        let page = |flag: u8, seconds: u64, seq: u32, content: &[u8]| {
            let mut b = b"OggS\0".to_vec();
            b.push(flag);
            b.extend((seconds * 48000).to_le_bytes());
            b.extend(1u32.to_le_bytes()); // stream
            b.extend(seq.to_le_bytes());
            b.extend([0; 4]); // checksum, not verified
            b.extend([1, content.len() as u8]);
            b.extend(content);
            b
        };
        let mut f = page(2, 0, 0, b"OpusHead\x01\x01\0\0\x80\xBB\0\0\0\0\0");
        f.extend(page(0, 0, 1, b"OpusTags\0\0\0\0\0\0\0\0"));
        for i in 1..=5 {
            if i == 3 {
                f.extend(junk);
            }
            f.extend(page(0, i, i as u32 + 1, &[0; 100]));
        }
        std::fs::write(p, f).unwrap();
    }

    #[test]
    fn apply_one_swaps_in_a_checked_copy() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("zuppa-swap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (p, torrent) = (dir.join("x.opus"), dir.join("torrent.opus"));
        let run = |junk: &[u8]| {
            let _ = std::fs::remove_file(&torrent);
            write_opus(&p, junk);
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
            std::fs::hard_link(&p, &torrent).unwrap();
            let before = std::fs::read(&p).unwrap();
            let tags = vec![("Title", String::new(), "New".into())];
            let res = super::apply_one(&super::PreviewRow { from: p.to_str().unwrap().into(), to: None, tags, confidence: 1.0 }, &[]);
            assert_eq!(std::fs::read(&torrent).unwrap(), before);
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "temporary file left behind");
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o640);
            (res, std::fs::read(&p).unwrap() == before)
        };
        let (saved, _) = run(b"");
        let title = super::read_tags(&p).title;
        let (refused, unchanged) = run(b"junk");
        std::fs::remove_dir_all(&dir).unwrap();
        saved.unwrap();
        assert_eq!(title.as_deref(), Some("New"));
        assert!(refused.expect_err("lost audio").to_string().contains("left as it was"));
        assert!(unchanged);
    }

    pub(crate) fn write_wav(p: &std::path::Path) {
        let data = [0u8; 8];
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + data.len() as u32).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes()); // PCM
        wav.extend(1u16.to_le_bytes()); // mono
        wav.extend(8000u32.to_le_bytes());
        wav.extend(16000u32.to_le_bytes());
        wav.extend(2u16.to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend((data.len() as u32).to_le_bytes());
        wav.extend(data);
        std::fs::write(p, wav).unwrap();
    }

    type WriteFixture = fn(&std::path::Path);

    /// Tagless FLAC: magic + a lone STREAMINFO block (44.1 kHz, mono, 16-bit, no frames).
    pub(crate) fn write_flac(p: &std::path::Path) {
        let mut f = b"fLaC".to_vec();
        f.extend([0x80, 0, 0, 34]); // last block, type STREAMINFO, 34 bytes
        f.extend(4096u16.to_be_bytes());
        f.extend(4096u16.to_be_bytes());
        f.extend([0; 6]); // min/max frame size unknown
        f.extend(((44100u64 << 44) | (15u64 << 36)).to_be_bytes());
        f.extend([0; 16]); // MD5
        std::fs::write(p, f).unwrap();
    }

    /// Tagless MP3: silent MPEG-1 Layer III frames (128 kbps, 44.1 kHz, 417 bytes); lofty needs consecutive frames to sync.
    pub(crate) fn write_mp3(p: &std::path::Path) {
        let mut frame = vec![0xFF, 0xFB, 0x90, 0x00];
        frame.resize(417, 0);
        std::fs::write(p, frame.repeat(4)).unwrap();
    }

    /// MP3 whose ID3v2.4 COMM frame has a NUL language (#45): apply_one must still write, keeping the comment.
    #[test]
    fn retag_mp3_with_nul_comment_language() {
        let p = std::env::temp_dir().join(format!("zuppa-comm-{}.mp3", std::process::id()));
        write_mp3(&p);
        let mut body = vec![0u8]; // Latin-1
        body.extend(b"\0\0\0"); // bad language
        body.extend(b"\0hello"); // empty description, text
        let mut frame = b"COMM".to_vec();
        frame.extend((body.len() as u32).to_be_bytes()); // < 128, so also a valid synchsafe size
        frame.extend([0, 0]);
        frame.extend(body);
        let mut id3 = b"ID3\x04\x00\x00".to_vec();
        id3.extend((frame.len() as u32).to_be_bytes());
        id3.extend(frame);
        id3.extend(std::fs::read(&p).unwrap());
        std::fs::write(&p, id3).unwrap();

        let row = super::PreviewRow { from: p.to_str().unwrap().into(), to: None, tags: vec![("Album", String::new(), "B".into())], confidence: 1.0 };
        super::apply_one(&row, &[]).unwrap();
        use lofty::{file::TaggedFileExt, prelude::*};
        let f = lofty::read_from_path(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        let tag = f.primary_tag().unwrap();
        assert_eq!(tag.album().as_deref(), Some("B"));
        assert_eq!(tag.comment().as_deref(), Some("hello"));
    }

    /// apply_one must create the format's native tag on an untagged file and read_tags must see it.
    #[test]
    fn retag_flac_and_mp3_fixtures() {
        let dir = std::env::temp_dir().join(format!("zuppa-fmt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cases: [(&str, WriteFixture, lofty::tag::TagType); 2] =
            [("x.flac", write_flac, lofty::tag::TagType::VorbisComments), ("x.mp3", write_mp3, lofty::tag::TagType::Id3v2)];
        for (name, write, tag_type) in cases {
            let p = dir.join(name);
            write(&p);
            let row = super::PreviewRow {
                from: p.to_str().unwrap().into(),
                to: None,
                tags: vec![("Album", String::new(), "B".into()), ("Album artist", String::new(), "A".into())],
                confidence: 1.0,
            };
            super::apply_one(&row, &[]).unwrap();
            let t = super::read_tags(&p);
            assert_eq!((t.album.as_deref(), t.album_artist.as_deref()), (Some("B"), Some("A")), "{name}");
            use lofty::file::TaggedFileExt;
            let f = lofty::read_from_path(&p).unwrap();
            assert!(f.tag(tag_type).is_some(), "{name} lacks {tag_type:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// URL slug for `/artists/{id}-{slug}` and `/albums/{id}-{slug}`; the id alone does the lookup.
pub fn slug(name: &str) -> String {
    let s: String = name.to_lowercase().chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    s.split('-').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-")
}

/// Leading id of an `{id}-{slug}` path segment (a bare id works too).
fn slug_id(seg: &str) -> Option<i64> {
    seg.split('-').next()?.parse().ok()
}

#[cfg(test)]
mod slug_tests {
    use super::*;

    #[test]
    fn image_dirs_skips_root_and_shared_folders() {
        let id = uuid::Uuid::from_u128;
        let f = |p: &str, album, artist| (format!("/m/{p}"), id(album), id(artist));
        let files = [
            f("loose.flac", 1, 10),
            f("A/One/1.flac", 1, 10),
            f("A/One/2.flac", 1, 10),
            f("A/Two/CD 01/1.flac", 2, 10),
            f("Mixed/1.flac", 3, 11),
            f("Mixed/2.flac", 4, 11),
            f("Mixed/3.flac", 3, 11),
            f("Genre/X/1.flac", 5, 12),
            f("Genre/Y/1.flac", 6, 13),
        ];
        let got: Vec<_> = super::image_dirs("/m/".as_ref(), &files).into_iter().map(|(d, a, i)| (d.display().to_string(), a, i)).collect();
        let want = [("/m/A", true, 10), ("/m/A/One", false, 1), ("/m/A/Two/CD 01", false, 2), ("/m/Genre/X", false, 5), ("/m/Genre/Y", false, 6)];
        assert_eq!(got, want.map(|(d, a, i)| (d.to_string(), a, id(i))));
    }

    #[test]
    fn has_image_finds_existing_images() {
        let d = std::env::temp_dir().join(format!("zuppa-cover-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("01 Song.flac"), b"x").unwrap();
        assert!(!super::has_image(&d, &["cover", "folder"]).unwrap());
        std::fs::write(d.join("Folder.JPG"), b"x").unwrap();
        assert!(super::has_image(&d, &["cover", "folder"]).unwrap());
        assert!(!super::has_image(&d, &["artist"]).unwrap());
        std::fs::remove_dir_all(&d).unwrap();
        assert!(super::has_image(&d, &["cover"]).is_err());
    }

    #[test]
    fn image_type_checks_magic_bytes() {
        assert_eq!(image_type(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(image_type(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(image_type(b"GIF89a"), None);
        assert_eq!(image_type(b""), None);
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("AC/DC — Back in Black!"), "ac-dc-back-in-black");
        assert_eq!(slug_id("42-pink-floyd"), Some(42));
        assert_eq!(slug_id("42"), Some(42));
        assert_eq!(slug_id("pink-floyd"), None);
    }

    /// Artist and album ids of a new artist and album; `custom` applies to both.
    async fn add_album(db: &PgPool, monitored: bool, custom: bool, fetched: bool) -> (i64, i64) {
        let artist: i64 = sqlx::query_scalar("INSERT INTO artists (mbid, name, sort_name, custom, refreshed_at) VALUES ($1, 'A', 'A', $2, now()) RETURNING id")
            .bind(Uuid::new_v4())
            .bind(custom)
            .fetch_one(db)
            .await
            .unwrap();
        let album = sqlx::query_scalar(
            "INSERT INTO release_groups (mbid, artist_id, title, monitored, custom, tracks_fetched) VALUES ($1, $2, 'B', $3, $4, $5) RETURNING id",
        )
        .bind(Uuid::new_v4())
        .bind(artist)
        .bind(monitored)
        .bind(custom)
        .bind(fetched)
        .fetch_one(db)
        .await
        .unwrap();
        (artist, album)
    }

    /// Tags 1 (rock) and 2 (jazz), and an indexer for rock only.
    async fn add_rock_indexer(db: &PgPool) {
        sqlx::raw_sql(
            "INSERT INTO tags (id, label) VALUES (1, 'rock'), (2, 'jazz');
             INSERT INTO indexers (id, name, url) VALUES (1, 'rock', 'http://x/api');
             INSERT INTO indexer_tags VALUES (1, 1);",
        )
        .execute(db)
        .await
        .unwrap();
    }

    /// "Delete files" of an album or artist leaves unsure matches on disk and in the review queue (#79).
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn delete_files_keeps_unsure_matches(db: PgPool) {
        let (artist, album) = add_album(&db, true, false, true).await;
        let dir = std::env::temp_dir().join(format!("zuppa-delete-unsure-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (sure, guess) = (dir.join("sure.mp3"), dir.join("guess.mp3"));
        let mut seen = Vec::new();
        for whole_artist in [false, true] {
            for (path, confidence) in [(&sure, 1.0f32), (&guess, 0.5)] {
                std::fs::write(path, b"music").unwrap();
                sqlx::query("INSERT INTO files (path, size, format, release_group_id, match_confidence) VALUES ($1, 1, 'mp3', $2, $3) ON CONFLICT DO NOTHING")
                    .bind(path.to_str().unwrap())
                    .bind(album)
                    .bind(confidence)
                    .execute(&db)
                    .await
                    .unwrap();
            }
            let (user, state) = (User { username: "u".into() }, State(AppState { db: db.clone() }));
            let res = match whole_artist {
                true => delete_artist(user, state, Path(artist), Form(DeleteForm { delete_files: true })).await,
                false => delete_album(user, state, Path(album)).await,
            };
            assert!(res.is_ok());
            let queue: Vec<String> = review_rows(&db, Scope::default()).await.unwrap().into_iter().map(|r| r.path).collect();
            seen.push((sure.exists(), guess.exists(), queue == [guess.to_str().unwrap()]));
        }
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(seen, [(false, true, true); 2]);
    }

    async fn found_sources(db: &PgPool, album: i64) -> (Vec<String>, Vec<String>) {
        let (sources, errors) = search_sources(db, album).await.unwrap();
        (sources.iter().map(|s| s.label().to_owned()).collect(), errors)
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn tagged_indexers_serve_matching_artists(db: PgPool) {
        let (artist, album) = add_album(&db, true, false, true).await;
        add_rock_indexer(&db).await;
        sqlx::raw_sql(
            "INSERT INTO indexers (id, name, url, enabled) VALUES (2, 'open', 'http://x/api', true), (3, 'off', 'http://x/api', false);
             INSERT INTO indexer_tags VALUES (3, 1);",
        )
        .execute(&db)
        .await
        .unwrap();
        for (tags, expected) in [(vec![], vec!["open"]), (vec![1], vec!["rock", "open"]), (vec![2], vec!["open"]), (vec![1, 2], vec!["rock", "open"])] {
            crate::tags::set(&mut db.acquire().await.unwrap(), crate::tags::On::Artist, artist, &tags).await.unwrap();
            let (sources, errors) = found_sources(&db, album).await;
            assert_eq!((sources, errors.len()), (expected.iter().map(|s| s.to_string()).collect(), 0), "artist tags {tags:?}");
        }
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn artists_page_filters_by_every_tag(db: PgPool) {
        let (artist, _) = add_album(&db, true, false, true).await;
        add_rock_indexer(&db).await;
        crate::tags::set(&mut db.acquire().await.unwrap(), crate::tags::On::Artist, artist, &[1]).await.unwrap();
        let query = Query(SearchQuery { q: String::new(), kind: String::new() });
        let Ok(res) = artists(User { username: "u".into() }, State(AppState { db }), query).await else { panic!("the page failed") };
        let page = String::from_utf8(axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
        // Jazz is on no artist yet.
        for part in [r#"<input type="checkbox" value="jazz">"#, r#"<input type="checkbox" value="rock">"#, r#"data-types="rock""#] {
            assert!(page.contains(part), "{part}");
        }
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn suggests_library_before_musicbrainz(db: PgPool) {
        let (artist, album) = add_album(&db, true, false, true).await;
        sqlx::query("UPDATE artists SET name = 'Blur' WHERE id = $1").bind(artist).execute(&db).await.unwrap();
        // Five earlier albums by Blur must not push out the one named after the search.
        sqlx::query("INSERT INTO release_groups (mbid, artist_id, title) SELECT gen_random_uuid(), $1, 'A' || n FROM generate_series(1, 5) n")
            .bind(artist)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("UPDATE release_groups SET title = 'The Blur' WHERE id = $1").bind(album).execute(&db).await.unwrap();
        let suggest = async |q: &str| {
            let query = Query(SearchQuery { q: q.into(), kind: String::new() });
            let Ok(res) = suggest_artists(User { username: "u".into() }, State(AppState { db: db.clone() }), query).await else { panic!("no suggestions") };
            String::from_utf8(axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap()
        };
        let page = suggest("blur").await;
        let at = |part: String| page.find(&part).unwrap_or_else(|| panic!("{part} is missing: {page}"));
        assert!(at(format!("/artists/{artist}-blur")) < at(format!("/albums/{album}-the-blur")));
        assert!(at(format!("/albums/{album}-the-blur")) < at("/artists?q=blur".into()));
        assert_eq!(page.matches("href=\"/albums/").count(), 5);
        // Nothing in the library: only the two MusicBrainz links. `%` is not a wildcard.
        assert_eq!(suggest("%").await.matches("role=\"option\"").count(), 2);
        assert!(!suggest(" ").await.contains("option"));
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn says_when_no_indexer_fits(db: PgPool) {
        let (_, album) = add_album(&db, true, false, true).await;
        let (sources, errors) = found_sources(&db, album).await;
        assert!(sources.is_empty() && errors[0].starts_with("No indexer is set up"), "{errors:?}");
        add_rock_indexer(&db).await;
        assert_eq!(found_sources(&db, album).await, (vec![], vec![NO_FIT.to_string()]));
        sqlx::query("INSERT INTO download_clients (kind, name, url) VALUES ('slskd', 'soulseek', 'http://x')").execute(&db).await.unwrap();
        assert_eq!(found_sources(&db, album).await, (vec!["soulseek".to_string()], vec![]));
    }

    async fn add_track(db: &PgPool, album: i64, position: i32, title: &str, custom: bool) {
        sqlx::query("INSERT INTO tracks (release_group_id, disc, position, title, recording_id, custom) VALUES ($1, 1, $2, $3, '', $4)")
            .bind(album)
            .bind(position)
            .bind(title)
            .bind(custom)
            .execute(db)
            .await
            .unwrap();
    }

    async fn titles(db: &PgPool, album: i64) -> Vec<String> {
        sqlx::query_scalar("SELECT title FROM tracks WHERE release_group_id = $1 ORDER BY disc, position").bind(album).fetch_all(db).await.unwrap()
    }

    fn vinyl_track(title: &str) -> mb::Track {
        mb::Track { disc: 1, position: 1, title: title.into(), recording_id: "r".into(), length_ms: None, format: Some("12\" Vinyl".into()) }
    }

    async fn fetched(db: &PgPool, album: i64) -> bool {
        sqlx::query_scalar("SELECT tracks_fetched FROM release_groups WHERE id = $1").bind(album).fetch_one(db).await.unwrap()
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn refetch_keeps_custom_songs(db: PgPool) {
        let (_, id) = add_album(&db, true, false, false).await;
        add_track(&db, id, 1, "Old", false).await;
        add_track(&db, id, 2, "Mine", true).await;
        store_tracklist(&db, id, &[vinyl_track("New")]).await.unwrap();
        assert_eq!(titles(&db, id).await, ["New", "Mine"]);
        let format: Option<String> =
            sqlx::query_scalar("SELECT format FROM tracks WHERE release_group_id = $1 AND position = 1").bind(id).fetch_one(&db).await.unwrap();
        assert_eq!(format.as_deref(), Some("12\" Vinyl"));
        assert!(fetched(&db, id).await);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn first_tracklist_replaces_typed_songs(db: PgPool) {
        let (_, id) = add_album(&db, true, false, false).await;
        add_track(&db, id, 1, "Typed", true).await;
        store_tracklist(&db, id, &[vinyl_track("Official")]).await.unwrap();
        assert_eq!(titles(&db, id).await, ["Official"]);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn failed_fetch_keeps_tracklist(db: PgPool) {
        let (_, id) = add_album(&db, true, false, false).await;
        add_track(&db, id, 1, "Old", false).await;
        // Not an MBID, so the request fails online and offline.
        let tracks = cached_tracklist(&db, id, "not-an-mbid").await.unwrap();
        assert_eq!(tracks.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(), ["Old"]);
        assert!(!fetched(&db, id).await);
    }

    async fn paths(db: &PgPool) -> Vec<String> {
        sqlx::query_scalar("SELECT path FROM files ORDER BY path").fetch_all(db).await.unwrap()
    }

    /// An unmounted drive leaves an empty folder; that must not erase what is known about the files.
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn scan_of_an_empty_folder_keeps_rows(db: PgPool) {
        let root = std::env::temp_dir().join(format!("zuppa-empty-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let new_library = scan(&db, 1, root.clone()).await;
        let (_, album) = add_album(&db, true, false, true).await;
        add_file(&db, album).await;
        let unmounted = scan(&db, 1, root.clone()).await;
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(new_library.unwrap(), 0);
        assert!(unmounted.is_err());
        assert_eq!(paths(&db).await, [format!("/m/{album}.mp3")]);
    }

    /// Two root folders under a fresh `dir`, the second one with id 2.
    async fn two_roots(db: &PgPool, dir: &str) -> [std::path::PathBuf; 2] {
        let dir = std::env::temp_dir().join(format!("zuppa-{dir}-{}", std::process::id()));
        // The second name starts with the first: only whole folder names may count.
        let roots = [dir.join("m"), dir.join("m 2")];
        for r in &roots {
            std::fs::create_dir_all(r).unwrap();
        }
        set_library_path(db, roots[0].to_str().unwrap()).await.unwrap();
        sqlx::query("INSERT INTO root_folders (id, name, path) VALUES (2, 'Two', $1)").bind(roots[1].to_str().unwrap()).execute(db).await.unwrap();
        roots
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn an_unmounted_root_folder_keeps_its_rows_while_others_are_scanned(db: PgPool) {
        let roots = two_roots(&db, "roots").await;
        let p = |root: usize, name: &str| roots[root].join(name).to_str().unwrap().to_owned();
        std::fs::write(p(0, "seen.mp3"), b"x").unwrap();
        // The last one is left from an earlier path of the first root folder.
        for path in [p(0, "gone.mp3"), p(1, "kept.mp3"), "/old/gone.mp3".into()] {
            sqlx::query("INSERT INTO files (path, size, format) VALUES ($1, 1, 'mp3')").bind(path).execute(&db).await.unwrap();
        }
        let empty = scan_all(&db).await.unwrap();
        let after_empty = paths(&db).await;
        std::fs::remove_dir_all(&roots[1]).unwrap();
        let missing = scan_all(&db).await.unwrap();
        let after_missing = paths(&db).await;
        std::fs::remove_dir_all(&roots[0]).unwrap();
        let none = scan_all(&db).await;
        std::fs::remove_dir_all(roots[0].parent().unwrap()).unwrap();
        for (found, failed) in [empty, missing] {
            assert_eq!((found, failed.len()), (1, 1));
            assert!(failed[0].starts_with(roots[1].to_str().unwrap()));
        }
        assert_eq!(after_empty, [p(1, "kept.mp3"), p(0, "seen.mp3")]);
        assert_eq!(after_missing, after_empty);
        assert!(none.is_err());
        assert_eq!(paths(&db).await, after_empty);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn a_root_folder_removed_during_a_scan_stays_forgotten(db: PgPool) {
        let roots = two_roots(&db, "removed").await;
        let seen = roots[0].join("seen.mp3");
        std::fs::write(&seen, b"x").unwrap();
        std::fs::write(roots[1].join("late.mp3"), b"x").unwrap();
        crate::root_folders::remove(&db, 2).await.unwrap();
        let late = scan(&db, 2, roots[1].clone()).await;
        let after_late = paths(&db).await;
        // Removed, along with its directory, while the first folder is scanned.
        sqlx::raw_sql(
            "INSERT INTO root_folders (id, name, path) VALUES (2, 'Two', '/nonexistent');
             CREATE FUNCTION remove_two() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN DELETE FROM root_folders WHERE id = 2; RETURN NULL; END';
             CREATE TRIGGER remove_two AFTER INSERT ON files EXECUTE FUNCTION remove_two()",
        )
        .execute(&db)
        .await
        .unwrap();
        let all = scan_all(&db).await;
        std::fs::remove_dir_all(roots[0].parent().unwrap()).unwrap();
        assert_eq!(after_late, [""; 0]);
        assert_eq!(late.unwrap(), 0);
        assert_eq!(all.unwrap(), (1, vec![]));
        assert_eq!(paths(&db).await, [seen.to_str().unwrap()]);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn root_folders_cannot_overlap(db: PgPool) {
        sqlx::query("INSERT INTO root_folders (name, path) VALUES ('Two', '/data/two')").execute(&db).await.unwrap();
        for path in ["/data/two", "/data/two/", "/data/two/a", "/data", "/"] {
            assert!(set_library_path(&db, path).await.is_err(), "{path}");
        }
        assert_eq!(library_path(&db).await.unwrap(), "/data/music");
        set_library_path(&db, " /data/two and more/ ").await.unwrap();
        assert_eq!(root_paths(&db).await.unwrap(), ["/data/two and more", "/data/two"]);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn migration_keeps_the_library_path(db: PgPool) {
        for (old, new) in [(Some("/srv/music/"), "/srv/music"), (Some("/"), "/"), (None, "/data/music")] {
            sqlx::raw_sql("ALTER TABLE artists DROP COLUMN root_folder_id; DROP FUNCTION root_folder_of; DROP TABLE root_folders CASCADE")
                .execute(&db)
                .await
                .unwrap();
            if let Some(old) = old {
                set_setting(&db, "library.path", old).await.unwrap();
            }
            sqlx::raw_sql(include_str!("../migrations/0040_root_folders.sql")).execute(&db).await.unwrap();
            assert_eq!(library_path(&db).await.unwrap(), new);
        }
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn new_artists_go_where_their_files_are(db: PgPool) {
        sqlx::query("INSERT INTO root_folders (id, name, path) VALUES (2, 'Two', '/two')").execute(&db).await.unwrap();
        let (matched, album) = add_album(&db, true, false, true).await;
        let (tagged, _) = add_album(&db, true, false, true).await;
        let (without, _) = add_album(&db, true, false, true).await;
        sqlx::query("UPDATE artists SET name = id::text").execute(&db).await.unwrap();
        for (path, rg) in [("/two/1", Some(album)), ("/two/2", Some(album)), ("/data/music/3", Some(album)), ("/two/4", None)] {
            sqlx::query(
                "INSERT INTO files (path, size, format, release_group_id, mb_artist_id) VALUES ($1, 1, 'mp3', $2, (SELECT mbid FROM artists WHERE id = $3))",
            )
            .bind(path)
            .bind(rg)
            .bind(tagged)
            .execute(&db)
            .await
            .unwrap();
        }
        sqlx::raw_sql(
            "INSERT INTO quality_profiles (id, name) VALUES (9, 'Other'); INSERT INTO tags (id, label) VALUES (9, 'two');
             UPDATE root_folders SET quality_profile_id = 9 WHERE id = 2; INSERT INTO root_folder_tags VALUES (2, 9);",
        )
        .execute(&db)
        .await
        .unwrap();
        // (root folder, has its quality profile, has its tag, monitors new albums)
        let state = async || -> Vec<(i64, bool, bool, bool)> {
            sqlx::query_as(
                "SELECT root_folder_id, quality_profile_id = 9, EXISTS (SELECT 1 FROM artist_tags WHERE artist_id = a.id AND tag_id = 9), monitor_new
                 FROM artists a ORDER BY id",
            )
            .fetch_all(&db)
            .await
            .unwrap()
        };
        for artist in [matched, tagged, without] {
            settle_new_artist(&db, artist, None).await.unwrap();
        }
        assert_eq!(state().await, [(2, true, true, false), (2, true, true, false), (1, false, false, false)]);
        // The add dialog sends no profile unless one is picked.
        set_monitoring(&db, matched, "all", false, &Picked::default()).await.unwrap();
        assert!(state().await[0].1);
        set_monitoring(&db, matched, "all", false, &Picked { quality_profile: "1".into(), ..Default::default() }).await.unwrap();
        assert!(!state().await[0].1, "an explicit pick wins");
        settle_new_artist(&db, without, Some(2)).await.unwrap();
        assert_eq!(state().await[2], (2, true, true, false));
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn a_root_folder_without_profiles_gives_the_defaults(db: PgPool) {
        sqlx::raw_sql(
            "INSERT INTO quality_profiles (id, name) VALUES (8, 'Eight'); INSERT INTO metadata_profiles (id, name, types, exclude) VALUES (8, 'Eight', '{EP}', '{}');
             INSERT INTO root_folders (id, name, path, quality_profile_id, metadata_profile_id) VALUES (2, 'Two', '/two', 8, 8), (3, 'Three', '/three', NULL, NULL)",
        )
        .execute(&db)
        .await
        .unwrap();
        let (artist, _) = add_album(&db, true, false, true).await;
        // The folder with its files, then the one the user picked.
        for (root, profile) in [(2, 8), (3, 1)] {
            settle_new_artist(&db, artist, Some(root)).await.unwrap();
            let state: (i64, i64, i64) =
                sqlx::query_as("SELECT root_folder_id, quality_profile_id, metadata_profile_id FROM artists").fetch_one(&db).await.unwrap();
            assert_eq!(state, (root, profile, profile));
        }
    }

    /// A scan and a user add the same artist at once: `save_artist` is what each does after its fetch.
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn adding_during_a_scan_keeps_the_users_choices(db: PgPool) {
        sqlx::raw_sql(
            "INSERT INTO root_folders (id, name, path) VALUES (2, 'Two', '/two'), (3, 'Three', '/three');
             INSERT INTO quality_profiles (id, name) VALUES (8, 'Eight'), (9, 'Nine');
             UPDATE root_folders SET quality_profile_id = 8 WHERE id = 2; UPDATE root_folders SET quality_profile_id = 9 WHERE id = 3;
             INSERT INTO tags (id, label) VALUES (8, 'two'), (9, 'three'); INSERT INTO root_folder_tags VALUES (2, 8), (3, 9);
             INSERT INTO files (path, size, format, artist, album) VALUES ('/two/1', 1, 'mp3', 'Someone feat. Nick', 'Album'), ('/two/2', 1, 'mp3', 'Nick', 'Album'),
                 ('/three/1', 1, 'mp3', 'Someone feat. Nick', 'Other'), ('/three/2', 1, 'mp3', 'Someone', 'Album'), ('/three/3', 1, 'mp3', 'Artist', 'Other')",
        )
        .execute(&db)
        .await
        .unwrap();
        let (mbid, album) = (Uuid::new_v4(), Uuid::new_v4());
        let save = async || {
            let artist = serde_json::json!({"id": mbid, "name": "Artist", "sort-name": "Artist", "aliases": [{"name": "Nick"}]});
            let group = serde_json::json!({"id": album, "title": "Album", "primary-type": "Album"});
            save_artist(&db, mbid, serde_json::from_value(artist).unwrap(), vec![serde_json::from_value(group).unwrap()], None).await.unwrap().0
        };
        // (root folder, quality profile, tags, monitors new albums, monitored albums)
        let state = async || -> (i64, i64, Vec<i64>, bool, i64) {
            sqlx::query_as(
                "SELECT root_folder_id, quality_profile_id, ARRAY(SELECT tag_id FROM artist_tags WHERE artist_id = a.id ORDER BY 1), monitor_new,
                        (SELECT count(*) FROM release_groups WHERE artist_id = a.id AND monitored) FROM artists a",
            )
            .fetch_one(&db)
            .await
            .unwrap()
        };
        // The scan is first: the artist is in its folder at once, not when the scan ends.
        let id = save().await;
        assert_eq!(state().await, (2, 8, vec![8], false, 0));
        // The user's add, which began before that, wins; the other folder's tags go.
        assert_eq!(save().await, id);
        let picked = Picked { root_folder: "3".into(), ..Default::default() };
        settle_new_artist(&db, id, picked.root()).await.unwrap();
        set_monitoring(&db, id, "all", true, &picked).await.unwrap();
        assert_eq!(state().await, (3, 9, vec![9], true, 1));
        // The user is first: the scan's fetch ends later and changes nothing.
        assert_eq!(save().await, id);
        assert_eq!(state().await, (3, 9, vec![9], true, 1));
    }

    /// `save_artist` is all a first link did before it failed; the second finds the official artist there.
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn linking_again_after_a_failure_keeps_the_settings(db: PgPool) {
        sqlx::raw_sql(
            "INSERT INTO root_folders (id, name, path) VALUES (50, 'Custom', '/custom');
             INSERT INTO quality_profiles (id, name) VALUES (50, 'Custom');
             INSERT INTO metadata_profiles (id, name, types, exclude) VALUES (50, 'Custom', '{Album}', '{}');
             INSERT INTO tags (id, label) VALUES (1, 'custom'), (2, 'automatic'); INSERT INTO root_folder_tags VALUES (1, 2);
             INSERT INTO artists (id, mbid, name, sort_name, custom, root_folder_id, quality_profile_id, metadata_profile_id)
                 VALUES (50, gen_random_uuid(), 'A', 'A', true, 50, 50, 50);
             INSERT INTO artist_tags VALUES (50, 1)",
        )
        .execute(&db)
        .await
        .unwrap();
        let mbid = Uuid::new_v4();
        let artist = serde_json::json!({"id": mbid, "name": "A", "sort-name": "A"});
        let (official, ..) = save_artist(&db, mbid, serde_json::from_value(artist).unwrap(), vec![], Some(50)).await.unwrap();
        assert_eq!(crate::custom::link_artist(&db, 50, mbid).await.unwrap(), official);
        let kept: Vec<(i64, i64, i64, i64)> =
            sqlx::query_as("SELECT root_folder_id, quality_profile_id, metadata_profile_id, t.tag_id FROM artists a JOIN artist_tags t ON t.artist_id = a.id")
                .fetch_all(&db)
                .await
                .unwrap();
        assert_eq!(kept, [(50, 50, 50, 1)]);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn adding_with_automatic_monitors_like_the_folder_with_the_files(db: PgPool) {
        sqlx::raw_sql(
            "UPDATE root_folders SET monitor = 'all', monitor_new = true;
             INSERT INTO root_folders (id, name, path, monitor, monitor_new) VALUES (2, 'Two', '/two', 'none', false);",
        )
        .execute(&db)
        .await
        .unwrap();
        let (artist, album) = add_album(&db, false, false, true).await;
        sqlx::query("UPDATE release_groups SET primary_type = 'Album'").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO files (path, size, format, release_group_id) VALUES ('/two/1', 1, 'mp3', $1)").bind(album).execute(&db).await.unwrap();
        // What the dialog sends, then (the album is monitored, new ones are).
        for (body, expected) in [
            ("monitor=&monitor_new=&root_folder=", (false, false)),
            ("monitor=all&monitor_new=&root_folder=", (true, false)),
            ("monitor=&monitor_new=true&root_folder=", (false, true)),
            ("monitor=&monitor_new=&root_folder=1", (true, true)),
            ("monitor=none&monitor_new=false&root_folder=1", (false, false)),
        ] {
            let uri = format!("/?mbid={}&{body}", Uuid::new_v4()).parse().unwrap();
            let Query(f) = Query::<AddForm>::try_from_uri(&uri).unwrap();
            settle_new_artist(&db, artist, f.profiles.root()).await.unwrap();
            monitor_as_picked(&db, artist, &f).await.unwrap();
            let got: (bool, bool) =
                sqlx::query_as("SELECT r.monitored, a.monitor_new FROM artists a JOIN release_groups r ON r.artist_id = a.id WHERE a.id = $1")
                    .bind(artist)
                    .fetch_one(&db)
                    .await
                    .unwrap();
            assert_eq!(got, expected, "{body}");
        }
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn scan_keeps_the_root_folder_of_artists_already_there(db: PgPool) {
        sqlx::query("INSERT INTO root_folders (id, name, path) VALUES (2, 'Two', '/two')").execute(&db).await.unwrap();
        let mbid = Uuid::new_v4();
        sqlx::query("INSERT INTO artists (mbid, name, sort_name) VALUES ($1, 'Old name', 'Old name')").bind(mbid).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO files (path, size, format, artist, mb_artist_id) VALUES ('/two/x.mp3', 1, 'mp3', 'Scan keeps folder', $1)")
            .bind(mbid)
            .execute(&db)
            .await
            .unwrap();
        // Cached, so nothing is looked up online: the tag name leads to the artist that is already there.
        let found = serde_json::from_value(serde_json::json!({"id": mbid, "name": "Scan keeps folder", "sort-name": "Scan keeps folder"})).unwrap();
        SEARCH_CACHE.lock().unwrap().insert("Scan keeps folder".into(), vec![found]);
        assert_eq!(add_confident_artists(&db).await.unwrap(), 0);
        let root: i64 = sqlx::query_scalar("SELECT root_folder_id FROM artists").fetch_one(&db).await.unwrap();
        assert_eq!(root, 1);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn rename_changes_root_folder_only_when_asked(db: PgPool) {
        sqlx::query("INSERT INTO root_folders (id, name, path) VALUES (2, 'Two', '/two')").execute(&db).await.unwrap();
        let (artist, album) = add_album(&db, true, false, true).await;
        sqlx::query("INSERT INTO files (path, size, format, title, release_group_id, match_confidence) VALUES ('/two/x.mp3', 1, 'mp3', 'T', $1, 1.0)")
            .bind(album)
            .execute(&db)
            .await
            .unwrap();
        let to = async |scope: Scope| plan(&db, scope).await.unwrap().2[0].to.clone().unwrap();
        let only = Scope { artist: Some(artist), ..Default::default() };
        assert!(to(only.clone()).await.starts_with("/two/A/"));
        assert!(to(Scope { relocate: true, ..only.clone() }).await.starts_with("/data/music/A/"));
        assert!(to(Scope { relocate: true, ..Default::default() }).await.starts_with("/two/A/"), "never the whole library");
        let view = rename_view(&db, &Scope { relocate: true, ..only }).await.unwrap().unwrap();
        assert_eq!(view.query, format!("?artist={artist}&move=true"));
        // The page's links must read back as the same scope.
        let uri = format!("/{}", view.query).parse().unwrap();
        assert!(Query::<Scope>::try_from_uri(&uri).unwrap().relocate);
    }

    #[test]
    fn copy_over_moves_without_overwriting() {
        let dir = std::env::temp_dir().join(format!("zuppa-move-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (from, to, taken) = (dir.join("a.mp3"), dir.join("b.mp3"), dir.join("c.mp3"));
        // Longer than the buffers that compare it.
        let music = vec![7u8; 100_000];
        std::fs::write(&from, &music).unwrap();
        std::fs::write(&taken, b"other").unwrap();
        let time = from.metadata().unwrap().modified().unwrap();
        let refused = copy_over(&from, &taken).is_err();
        let untouched = std::fs::read(&from).unwrap() == music && std::fs::read(&taken).unwrap() == b"other";
        copy_over(&from, &to).unwrap();
        let moved = std::fs::read(&to).unwrap() == music && !from.exists() && to.metadata().unwrap().modified().unwrap() == time;
        let differs = !same_content(&to, &taken).unwrap();
        let left = std::fs::read_dir(&dir).unwrap().count();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(refused && untouched && moved && differs);
        assert_eq!(left, 2, "no temporary file stays");
    }

    /// A crash can leave the temporary file as a hardlink to the song moved last.
    #[test]
    fn copy_over_keeps_the_song_moved_before_a_crash() {
        let dir = std::env::temp_dir().join(format!("zuppa-move-crash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (moved, from, to) = (dir.join("a.mp3"), dir.join("b.mp3"), dir.join("c.mp3"));
        std::fs::write(&moved, b"first").unwrap();
        std::fs::hard_link(&moved, dir.join(".zuppa-move")).unwrap();
        std::fs::write(&from, b"second").unwrap();
        copy_over(&from, &to).unwrap();
        let left = (std::fs::read(&moved).unwrap(), std::fs::read(&to).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(left, (b"first".to_vec(), b"second".to_vec()));
    }

    /// The first start creates the library folder; one that had songs is on a drive that isn't mounted.
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn ensure_root_only_creates_a_new_library(db: PgPool) {
        let root = std::env::temp_dir().join(format!("zuppa-ensure-{}", std::process::id()));
        set_library_path(&db, root.to_str().unwrap()).await.unwrap();
        ensure_root(&db).await.unwrap();
        std::fs::remove_dir(&root).unwrap();
        sqlx::query("INSERT INTO files (path, size, format) VALUES ($1, 1, 'mp3')").bind(root.join("a.mp3").to_str().unwrap()).execute(&db).await.unwrap();
        ensure_root(&db).await.unwrap();
        assert!(!root.exists());
    }

    /// What `copy_over` uses where there are no hardlinks.
    #[test]
    fn rename_new_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("zuppa-rename-new-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (from, to, taken, dangling) = (dir.join("a"), dir.join("b"), dir.join("c"), dir.join("d"));
        std::fs::write(&from, b"music").unwrap();
        std::fs::write(&taken, b"other").unwrap();
        std::os::unix::fs::symlink(dir.join("missing"), &dangling).unwrap();
        let refused = [&taken, &dangling].map(|p| rename_new(&from, p).map_err(|e| e.kind()));
        // The check itself fails: "c" is not a folder.
        let unchecked = rename_new(&from, &taken.join("x")).map_err(|e| e.kind());
        let untouched = std::fs::read(&from).unwrap() == b"music" && std::fs::read(&taken).unwrap() == b"other" && dangling.is_symlink();
        rename_new(&from, &to).unwrap();
        let moved = std::fs::read(&to).unwrap() == b"music" && !from.exists();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(refused, [Err(std::io::ErrorKind::AlreadyExists); 2]);
        assert_eq!(unchecked, Err(std::io::ErrorKind::NotADirectory));
        assert!(untouched && moved);
    }

    /// Files in a folder that can't be read keep their rows; deleted ones elsewhere don't, even in a folder with a similar name.
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn scan_keeps_rows_of_unreadable_folders(db: PgPool) {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("zuppa-unreadable-{}", std::process::id()));
        let locked = root.join("A/locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(root.join("seen.mp3"), b"x").unwrap();
        let p = |name: &str| root.join(name).to_str().unwrap().to_owned();
        for name in ["A/locked/kept.mp3", "A/locked 2/gone.mp3", "gone.mp3"] {
            sqlx::query("INSERT INTO files (path, size, format) VALUES ($1, 1, 'mp3')").bind(p(name)).execute(&db).await.unwrap();
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads any folder, so there is nothing to test.
        let is_root = std::fs::read_dir(&locked).is_ok();
        let scanned = scan(&db, 1, root.clone()).await;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(scanned.unwrap(), 1);
        if !is_root {
            assert_eq!(paths(&db).await, [p("A/locked/kept.mp3"), p("seen.mp3")]);
        }
    }

    /// Closing the page during a rename must not leave rows behind with the old paths, as the next scan would forget their matches.
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn rename_finishes_when_the_page_is_closed(db: PgPool) {
        const FILES: i32 = 50;
        let root = std::env::temp_dir().join(format!("zuppa-rename-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        set_library_path(&db, root.to_str().unwrap()).await.unwrap();
        let (_, album) = add_album(&db, true, false, true).await;
        let old = |i: i32| root.join(format!("{i}.mp3"));
        for i in 1..=FILES {
            std::fs::write(old(i), b"x").unwrap();
            sqlx::query(
                "INSERT INTO files (path, size, format, album_artist, album, title, track, release_group_id, manual_release_group_id, match_confidence)
                 VALUES ($1, 1, 'mp3', 'A', 'B', 'T', $2, $3, $3, 1.0)",
            )
            .bind(old(i).to_str().unwrap())
            .bind(i)
            .bind(album)
            .execute(&db)
            .await
            .unwrap();
        }
        let user = User { username: "u".into() };
        let request = apply(user, State(AppState { db: db.clone() }), Query(Scope::default()));
        // Drops the request once the first file has moved, as a closed page does.
        tokio::select! {
            biased;
            _ = async { while old(1).exists() { tokio::time::sleep(std::time::Duration::from_millis(1)).await } } => {}
            _ = request => {}
        }
        let mut saved = 0i64;
        for _ in 0..100 {
            saved = sqlx::query_scalar("SELECT count(*) FROM files WHERE starts_with(path, $1) AND manual_release_group_id = $2")
                .bind(root.join("A").to_str().unwrap())
                .bind(album)
                .fetch_one(&db)
                .await
                .unwrap();
            if saved == i64::from(FILES) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let moved = (1..=FILES).filter(|i| !old(*i).exists()).count();
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!((moved, saved), (FILES as usize, i64::from(FILES)));
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn review_finds_albums_of_other_artists(db: PgPool) {
        let (listed, _) = add_album(&db, true, false, true).await;
        let (_, other) = add_album(&db, true, false, true).await;
        let found = async |q: &str, not: &[i64]| other_albums(&db, q, not).await.unwrap().iter().map(|a| a.id).collect::<Vec<_>>();
        assert_eq!(found("a b", &[listed]).await, [other]);
        assert_eq!(found("a b", &[]).await.len(), 2);
        assert!(found("nothing", &[]).await.is_empty() && found(" ", &[]).await.is_empty());
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn a_file_without_a_picked_album_can_be_skipped(db: PgPool) {
        let (_, album) = add_album(&db, true, false, true).await;
        add_file(&db, album).await;
        let id: i64 = sqlx::query_scalar("SELECT id FROM files").fetch_one(&db).await.unwrap();
        let send = async |body: &'static str| {
            let form = <Form<DecideForm> as axum::extract::FromRequest<()>>::from_request(
                axum::http::Request::post("/").header("content-type", "application/x-www-form-urlencoded").body(body.into()).unwrap(),
                &(),
            )
            .await
            .unwrap();
            decide(User { username: "t".into() }, Default::default(), State(AppState { db: db.clone() }), Path(id), Query(Scope::default()), form)
                .await
                .ok()
                .unwrap()
                .status()
        };
        assert_eq!(send("album=&q=x&action=accept").await, 400);
        assert!(send("album=&q=x&action=skip").await.is_redirection());
        assert!(sqlx::query_scalar::<_, bool>("SELECT ignored FROM files").fetch_one(&db).await.unwrap());
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn confirming_an_album_keeps_to_its_folder_and_tag(db: PgPool) {
        let (_, album) = add_album(&db, true, false, true).await;
        let mut ids = Vec::new();
        // Two of the album, one with another guess; then a subfolder, another tag, no tag twice and one confirmed before.
        for (path, tag, confidence) in [
            ("/m/a/1", Some("X"), None),
            ("/m/a/2", Some("X"), None),
            ("/m/a/3", Some("X"), Some(0.5f32)),
            ("/m/a/b/4", Some("X"), None),
            ("/m/a/5", Some("Y"), None),
            ("/m/a/6", None, None),
            ("/m/a/7", Some(" "), None),
            ("/m/a/8", Some("X"), Some(1.0)),
        ] {
            let sql = "INSERT INTO files (path, size, format, album, match_confidence, release_group_id)
                       VALUES ($1, 1, 'mp3', $2, $3, CASE WHEN $3::real IS NOT NULL THEN $4 END) RETURNING id";
            ids.push(sqlx::query_scalar::<_, i64>(sql).bind(path).bind(tag).bind(confidence).bind(album).fetch_one(&db).await.unwrap());
        }
        let send = async |id: i64, album: i64, only: Scope| {
            let form = Form(DecideForm { action: "accept_all".into(), album: album.to_string() });
            let res = decide(User { username: "t".into() }, Default::default(), State(AppState { db: db.clone() }), Path(id), Query(only), form).await;
            res.ok().unwrap().status()
        };
        let pinned =
            async || sqlx::query_scalar::<_, i64>("SELECT id FROM files WHERE manual_release_group_id IS NOT NULL ORDER BY id").fetch_all(&db).await.unwrap();
        // No such album, no tag, or outside the page's filter: nothing is saved.
        assert_eq!(send(ids[0], album + 1, Scope::default()).await, 409);
        assert_eq!(send(ids[5], album, Scope::default()).await, 409);
        assert_eq!(send(ids[6], album, Scope::default()).await, 409);
        assert_eq!(send(ids[0], album, Scope { album: Some(album), ..Default::default() }).await, 409);
        assert_eq!(pinned().await, [] as [i64; 0]);
        assert_eq!(send(ids[0], album, Scope::default()).await, 200);
        assert_eq!(pinned().await, ids[..3]);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn files_match_symbol_titles_exactly(db: PgPool) {
        let (artist, plus) = add_album(&db, true, false, true).await;
        sqlx::query("UPDATE artists SET name = 'Ed', sort_name = 'Sheeran, Ed', aliases = '{Teddy}' WHERE id = $1").bind(artist).execute(&db).await.unwrap();
        sqlx::query("UPDATE release_groups SET title = '+' WHERE id = $1").bind(plus).execute(&db).await.unwrap();
        let divide: i64 = sqlx::query_scalar("INSERT INTO release_groups (artist_id, mbid, title) VALUES ($1, gen_random_uuid(), '÷') RETURNING id")
            .bind(artist)
            .fetch_one(&db)
            .await
            .unwrap();
        let add = "INSERT INTO release_groups (artist_id, mbid, title) VALUES ($1, gen_random_uuid(), '…'), ($1, gen_random_uuid(), '−') RETURNING id";
        let [dots, minus] = sqlx::query_scalar::<_, i64>(add).bind(artist).fetch_all(&db).await.unwrap()[..] else { panic!() };
        let add = "INSERT INTO release_groups (artist_id, mbid, title) VALUES ($1, gen_random_uuid(), '( )'), ($1, gen_random_uuid(), '[]') RETURNING id";
        let [round, square] = sqlx::query_scalar::<_, i64>(add).bind(artist).fetch_all(&db).await.unwrap()[..] else { panic!() };
        let mut expected = Vec::new();
        for name in ["Ed", "Sheeran, Ed", "Teddy"] {
            for (tag, album) in [
                ("+", Some(plus)),
                ("÷", Some(divide)),
                ("...", Some(dots)),
                ("-", Some(minus)),
                ("()", Some(round)),
                ("[ ]", Some(square)),
                ("×", None),
                ("", None),
                ("  ", None),
            ] {
                let sql = "INSERT INTO files (path, size, format, artist, album) VALUES ($1 || '/' || $2, 1, 'mp3', $1, $2)";
                sqlx::query(sql).bind(name).bind(tag).execute(&db).await.unwrap();
                expected.push((format!("{name}/{tag}"), album));
            }
        }
        match_files(&db).await.unwrap();
        let mut found: Vec<(String, Option<i64>)> = sqlx::query_as("SELECT path, release_group_id FROM files").fetch_all(&db).await.unwrap();
        found.sort();
        expected.sort();
        assert_eq!(found, expected);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn files_match_by_sort_name(db: PgPool) {
        let mut albums = Vec::new();
        // The last one is really called what the first one sorts as.
        for (name, sort) in [("マキシマム", "Maximum"), ("David Bowie", "Bowie, David"), ("ホルモン", "Hormone"), ("Hormone", "Hormone"), ("!!!", "!!!")]
        {
            let (artist, album) = add_album(&db, true, false, true).await;
            sqlx::query("UPDATE artists SET name = $2, sort_name = $3 WHERE id = $1").bind(artist).bind(name).bind(sort).execute(&db).await.unwrap();
            albums.push((artist, album));
        }
        let file = async |artist: &str, album: &str| -> i64 {
            sqlx::query_scalar("INSERT INTO files (path, size, format, artist, album) VALUES ($1 || $2, 1, 'mp3', $1, $2) RETURNING id")
                .bind(artist)
                .bind(album)
                .fetch_one(&db)
                .await
                .unwrap()
        };
        let (latin, feat) = (file("MAXIMUM", "b").await, file("Maximum feat. Someone", "B").await);
        let (sorted, real) = (file("Bowie, David", "B").await, file("Hormone", "B").await);
        let (other_title, unknown) = (file("Maximum", "C").await, file("Nobody", "B").await);
        match_files(&db).await.unwrap();
        let matched = async |id: i64| -> (Option<i64>, Option<f32>) {
            sqlx::query_as("SELECT release_group_id, match_confidence FROM files WHERE id = $1").bind(id).fetch_one(&db).await.unwrap()
        };
        assert_eq!(matched(latin).await, (Some(albums[0].1), Some(0.8)));
        assert_eq!(matched(feat).await.0, Some(albums[0].1));
        assert_eq!(matched(sorted).await.0, Some(albums[1].1));
        assert_eq!(matched(real).await.0, Some(albums[3].1));
        assert_eq!(matched(other_title).await.0, None);
        assert_eq!(matched(unknown).await.0, None);
        // The unmatched one lists the artist's albums, and the artist isn't suggested again.
        let rows = review_rows(&db, Scope::default()).await.unwrap();
        assert_eq!(rows.iter().find(|r| r.id == other_title).unwrap().artist_ids, [albums[0].0]);
        let suggested: Vec<(String, i64)> = sqlx::query_as(suggestions_sql!()).fetch_all(&db).await.unwrap();
        assert_eq!(suggested, [("Nobody".to_owned(), 1)]);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn files_match_by_alias(db: PgPool) {
        let mut albums = Vec::new();
        for (name, sort, aliases) in [
            ("マキシマム", "Maximum", vec!["MTH", "Shared", "Real", "Sorted", "?"]),
            ("Other", "Other", vec!["Shared"]),
            ("Real", "Real", vec![]),
            ("X", "Sorted", vec![]),
        ] {
            let (artist, album) = add_album(&db, true, false, true).await;
            sqlx::query("UPDATE artists SET name = $2, sort_name = $3, aliases = $4 WHERE id = $1")
                .bind(artist)
                .bind(name)
                .bind(sort)
                .bind(aliases)
                .execute(&db)
                .await
                .unwrap();
            albums.push((artist, album));
        }
        let mut files = Vec::new();
        for (artist, album) in [("mth", "b"), ("MTH feat. Someone", "B"), ("Real", "B"), ("Sorted", "B"), ("Shared", "B"), ("MTH", "C"), ("!", "B")] {
            let sql = "INSERT INTO files (path, size, format, artist, album) VALUES ($1 || $2, 1, 'mp3', $1, $2) RETURNING id";
            files.push(sqlx::query_scalar::<_, i64>(sql).bind(artist).bind(album).fetch_one(&db).await.unwrap());
        }
        match_files(&db).await.unwrap();
        let matched: Vec<Option<i64>> = sqlx::query_scalar("SELECT release_group_id FROM files ORDER BY id").fetch_all(&db).await.unwrap();
        // The real name and the sort name beat the alias; one shared by two artists, another title and a bare "!" stay unmatched.
        assert_eq!(matched, [Some(albums[0].1), Some(albums[0].1), Some(albums[2].1), Some(albums[3].1), None, None, None]);
        let rows = review_rows(&db, Scope::default()).await.unwrap();
        let listed = |file: i64| {
            let mut ids = rows.iter().find(|r| r.id == file).unwrap().artist_ids.clone();
            ids.sort();
            ids
        };
        assert_eq!(listed(files[4]), [albums[0].0, albums[1].0]);
        assert_eq!(listed(files[5]), [albums[0].0]);
        assert!(listed(files[6]).is_empty());
        let suggested: Vec<(String, i64)> = sqlx::query_as(suggestions_sql!()).fetch_all(&db).await.unwrap();
        assert!(suggested.is_empty(), "{suggested:?}");
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn adding_from_review_goes_back_there(db: PgPool) {
        // Already added, so nothing is fetched and its monitoring stays.
        let (artist, album) = add_album(&db, false, false, true).await;
        let mbid: Uuid = sqlx::query_scalar("SELECT mbid FROM artists WHERE id = $1").bind(artist).fetch_one(&db).await.unwrap();
        let form = AddForm { mbid, monitor: "all".into(), monitor_new: String::new(), profiles: Picked::default() };
        let only = Scope { artist: Some(artist), ..Default::default() };
        let state = State(AppState { db: db.clone() });
        let res =
            review_add_artist(User { username: "t".into() }, state, Query(only), Query(ReviewTag { tag: "Other Name".into() }), Form(form)).await.ok().unwrap();
        assert_eq!(res.headers()["location"], format!("/library/review?artist={artist}"));
        assert!(!sqlx::query_scalar::<_, bool>("SELECT monitored FROM release_groups WHERE id = $1").bind(album).fetch_one(&db).await.unwrap());
        assert_eq!(sqlx::query_scalar::<_, String>("SELECT key FROM ignored_artist_names").fetch_all(&db).await.unwrap(), ["othername"]);
    }

    #[test]
    fn scope_never_widens() {
        let of = |artists: Option<&str>| Scope { artists: artists.map(str::to_owned), ..Default::default() }.artist_ids();
        assert_eq!(of(None), None);
        assert_eq!(of(Some("3, 1,x,3")), Some(vec![1, 3]));
        assert_eq!(of(Some("")), Some(vec![]));
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn rename_and_review_keep_to_the_selected_artists(db: PgPool) {
        let mut artists = Vec::new();
        for _ in 0..3 {
            let (artist, album) = add_album(&db, true, false, true).await;
            add_file(&db, album).await;
            artists.push(artist);
        }
        let scope = |ids: &[i64]| Scope { artists: Some(ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")), ..Default::default() };
        // (confidence, whether the files are up for renaming; else they wait for review)
        for (confidence, rename) in [(1.0f32, true), (0.5, false)] {
            sqlx::query("UPDATE files SET match_confidence = $1").bind(confidence).execute(&db).await.unwrap();
            for ids in [&artists[..2], &artists[..1], &[]] {
                let found = (plan(&db, scope(ids)).await.unwrap().1, review_rows(&db, scope(ids)).await.unwrap().len());
                assert_eq!(found, if rename { (ids.len(), 0) } else { (0, ids.len()) }, "{ids:?}");
            }
        }
        let view = scope_view(&db, &scope(&artists[..2])).await.unwrap().unwrap();
        assert_eq!(view.query, format!("?artists={},{}", artists[0], artists[1]));
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn monitoring_selected_artists_keeps_what_is_not_picked(db: PgPool) {
        let (a, _) = add_album(&db, false, false, true).await;
        let (b, _) = add_album(&db, false, false, true).await;
        let (other, _) = add_album(&db, false, false, true).await;
        sqlx::query("UPDATE release_groups SET primary_type = 'Album'").execute(&db).await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO metadata_profiles (id, name, types, exclude) VALUES (8, 'Albums', '{Album}', '{}'), (9, 'Nothing', '{}', '{}');
             INSERT INTO quality_profiles (id, name) VALUES (9, 'Other');",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query("UPDATE artists SET monitor_new = true, metadata_profile_id = 8 WHERE id = $1").bind(a).execute(&db).await.unwrap();
        let post = async |monitor: &str, new: &str, quality: &str, metadata: &str| {
            let profiles = Picked { quality_profile: quality.into(), metadata_profile: metadata.into(), ..Default::default() };
            let form = MonitorSelected { ids: format!("{b},{a}"), monitor: monitor.into(), monitor_new: new.into(), profiles };
            assert!(monitor_selected(User { username: "u".into() }, State(AppState { db: db.clone() }), Form(form)).await.is_ok());
        };
        // (monitor_new, quality profile, metadata profile, an album is monitored)
        let state = async |id: i64| -> (bool, i64, i64, bool) {
            sqlx::query_as(
                "SELECT monitor_new, quality_profile_id, metadata_profile_id, (SELECT bool_or(monitored) FROM release_groups WHERE artist_id = a.id)
                 FROM artists a WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap()
        };
        let untouched = state(other).await;
        let (new, quality, metadata, _) = untouched;
        post("all", "", "", "").await;
        assert_eq!((state(a).await, state(b).await), ((true, quality, 8, true), (new, quality, metadata, true)));
        // Unknown profiles are kept out too.
        post("", "false", "9", "999").await;
        assert_eq!((state(a).await, state(b).await), ((false, 9, 8, true), (false, 9, metadata, true)));
        // The new profile counts at once: it allows no album.
        post("all", "", "", "9").await;
        assert_eq!((state(a).await, state(b).await), ((false, 9, 9, false), (false, 9, 9, false)));
        assert_eq!(state(other).await, untouched);
    }

    /// Only a custom artist, as an official one would be fetched from the internet.
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn refreshing_selected_custom_artists_does_nothing(db: PgPool) {
        let (artist, _) = add_album(&db, false, true, true).await;
        let form = Form(Selected { ids: artist.to_string() });
        assert!(refresh_selected(User { username: "u".into() }, State(AppState { db: db.clone() }), form).await.is_ok());
        let kept: bool = sqlx::query_scalar("SELECT refreshed_at IS NOT NULL FROM artists").fetch_one(&db).await.unwrap();
        assert!(kept);
    }

    async fn add_file(db: &PgPool, album: i64) {
        sqlx::query("INSERT INTO files (path, size, format, release_group_id) VALUES ($1, 1, 'mp3', $2)")
            .bind(format!("/m/{album}.mp3"))
            .bind(album)
            .execute(db)
            .await
            .unwrap();
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn outdated_tracklists_include_unmonitored(db: PgPool) {
        let (_, unmonitored) = add_album(&db, false, false, false).await;
        let (_, monitored) = add_album(&db, true, false, false).await;
        let (_, current) = add_album(&db, true, false, true).await;
        let (_, no_files) = add_album(&db, true, false, false).await;
        let (_, custom) = add_album(&db, true, true, false).await;
        for id in [unmonitored, monitored, current, custom] {
            add_file(&db, id).await;
        }
        let ids: Vec<i64> = outdated_tracklists(&db).await.unwrap().into_iter().map(|a| a.0).collect();
        assert_eq!(ids, [monitored, unmonitored]);
        assert!(!ids.contains(&no_files));
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn mark_outdated_spares_custom_and_picked(db: PgPool) {
        let (artist, album) = add_album(&db, true, false, true).await;
        let (custom_artist, custom_album) = add_album(&db, true, true, true).await;
        add_track(&db, album, 1, "Official", false).await;
        add_track(&db, custom_album, 1, "Typed", true).await;
        let key = async |table: &str, kind: &str, id: i64| -> String {
            let mbid: Uuid = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT mbid FROM {table} WHERE id = $1"))).bind(id).fetch_one(&db).await.unwrap();
            format!("{kind}:{mbid}")
        };
        let mut kept = vec![key("artists", "artist", custom_artist).await, key("release_groups", "cover", custom_album).await, "cover:picked".to_owned()];
        let gone = [key("artists", "artist", artist).await, key("release_groups", "cover", album).await];
        for (k, data, manual) in
            [(&kept[0], None, false), (&kept[1], None, false), (&kept[2], Some(b"x"), true), (&gone[0], Some(b"x"), false), (&gone[1], None, false)]
        {
            sqlx::query("INSERT INTO images (key, data, manual) VALUES ($1, $2, $3)")
                .bind(k)
                .bind(data.map(|d| d.to_vec()))
                .bind(manual)
                .execute(&db)
                .await
                .unwrap();
        }

        mark_outdated(&db).await.unwrap();

        let due: Vec<i64> = sqlx::query_scalar("SELECT id FROM artists WHERE refreshed_at IS NULL").fetch_all(&db).await.unwrap();
        assert_eq!(due, [artist]);
        assert!(!fetched(&db, album).await && fetched(&db, custom_album).await);
        assert_eq!((titles(&db, album).await, titles(&db, custom_album).await), (vec!["Official".to_owned()], vec!["Typed".to_owned()]));
        let mut left: Vec<String> = sqlx::query_scalar("SELECT key FROM images").fetch_all(&db).await.unwrap();
        left.sort();
        kept.sort();
        assert_eq!(left, kept);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn monitoring_an_album_answers_with_what_changed(db: PgPool) {
        let (_, album) = add_album(&db, false, false, true).await;
        sqlx::query("UPDATE release_groups SET first_release_date = '2020'").execute(&db).await.unwrap();
        let toggle = async |id: i64| {
            let Ok(res) = toggle_monitor(User { username: "u".into() }, State(AppState { db: db.clone() }), Path(id)).await else { panic!("failed") };
            let status = res.status();
            (status, String::from_utf8(axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap())
        };
        let badge = r#"<span class="tag is-rounded is-warning ml-1">1</span>"#;

        let (_, on) = toggle(album).await;
        for place in ["card", "list", "page"] {
            assert!(on.contains(&format!("innerHTML:.monitor-{place}-{album}")), "{on}");
        }
        assert_eq!(on.matches("Stop monitoring B").count(), 3, "{on}");
        assert_eq!(on.matches(r#"data-cats="monitored|missing""#).count(), 3, "{on}");
        assert!(on.contains("1 of 1 monitored") && on.contains(r#"data-cat="missing""#) && on.contains(badge), "{on}");
        assert!(on.contains(r#"<span class="tag is-success">Monitored</span>"#), "{on}");

        let (_, off) = toggle(album).await;
        assert_eq!(off.matches(r#"data-cats="unmonitored""#).count(), 3, "{off}");
        assert!(off.contains("Monitor album") && !off.contains("of 1 monitored") && !off.contains(r#"data-cat="missing""#) && !off.contains(badge), "{off}");

        assert_eq!(toggle(album + 1).await.0, axum::http::StatusCode::NOT_FOUND);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn deleting_files_forgets_imports(db: PgPool) {
        let (_, album) = add_album(&db, true, false, true).await;
        // Its client can't be reached, which must not keep the row either.
        sqlx::query("INSERT INTO download_clients (id, kind, name, url) VALUES (99, 'qbittorrent', 'Gone', 'http://127.0.0.1:1')").execute(&db).await.unwrap();
        let import = "INSERT INTO downloads (release_group_id, title, state, client_id) VALUES ($1, 't', 'imported', 99), ($1, 't', 'failed', NULL)";
        let files = "INSERT INTO files (path, size, format, release_group_id, match_confidence)
                     VALUES ('/m/gone1.mp3', 1, 'mp3', $1, 1.0), ('/m/gone2.mp3', 1, 'mp3', $1, 1.0) RETURNING id";
        let states = async || sqlx::query_scalar::<_, String>("SELECT state FROM downloads ORDER BY id").fetch_all(&db).await.unwrap();
        let monitored = async || sqlx::query_scalar::<_, bool>("SELECT monitored FROM release_groups WHERE id = $1").bind(album).fetch_one(&db).await.unwrap();
        let user = || User { username: "u".into() };
        let state = || State(AppState { db: db.clone() });

        sqlx::query(import).bind(album).execute(&db).await.unwrap();
        let ids: Vec<i64> = sqlx::query_scalar(files).bind(album).fetch_all(&db).await.unwrap();
        assert!(delete_song(user(), state(), Path(ids[0])).await.is_ok());
        assert_eq!(states().await, ["imported", "failed"], "a song is left");
        assert!(monitored().await, "a song is left");
        assert!(delete_song(user(), state(), Path(ids[1])).await.is_ok());
        assert_eq!(states().await, ["failed"]);
        assert!(!monitored().await, "or auto search would grab the album again");

        sqlx::query(import).bind(album).execute(&db).await.unwrap();
        sqlx::query(files).bind(album).execute(&db).await.unwrap();
        assert!(delete_album(user(), state(), Path(album)).await.is_ok());
        assert_eq!(states().await, ["failed", "failed"]);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn leaving_the_page_does_not_stop_a_deletion(db: PgPool) {
        let (_, album) = add_album(&db, true, false, true).await;
        add_file(&db, album).await;
        sqlx::query("UPDATE files SET match_confidence = 1.0").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO downloads (release_group_id, title, state) VALUES ($1, 't', 'imported')").bind(album).execute(&db).await.unwrap();
        // An import is running, and the user leaves while the deletion waits for it.
        let import = crate::downloads::IMPORTING.lock().await;
        let request = delete_album(User { username: "u".into() }, State(AppState { db: db.clone() }), Path(album));
        assert!(tokio::time::timeout(std::time::Duration::from_secs(1), request).await.is_err());
        let monitored: bool = sqlx::query_scalar("SELECT monitored FROM release_groups WHERE id = $1").bind(album).fetch_one(&db).await.unwrap();
        assert!(!monitored);
        drop(import);
        for _ in 0..100 {
            if sqlx::query_scalar::<_, i64>("SELECT count(*) FROM downloads").fetch_one(&db).await.unwrap() == 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the import was not forgotten");
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn mark_outdated_spares_typed_tracklists(db: PgPool) {
        // The source had no tracklist for this official album, so the user typed it.
        let (_, album) = add_album(&db, true, false, true).await;
        add_track(&db, album, 1, "Typed", true).await;
        mark_outdated(&db).await.unwrap();
        assert!(fetched(&db, album).await);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn outdated_tracklists_still_count_as_checked(db: PgPool) {
        let (_, outdated) = add_album(&db, true, false, false).await;
        add_track(&db, outdated, 1, "One", false).await;
        add_track(&db, outdated, 2, "Two", false).await;
        let (_, missing) = add_album(&db, true, false, false).await;
        for id in [outdated, missing] {
            add_file(&db, id).await;
        }
        sqlx::query("UPDATE files SET disc = 1, track = 1").execute(&db).await.unwrap();
        let unchecked: Vec<i64> = unchecked_albums(&db).await.unwrap().into_iter().map(|a| a.0).collect();
        assert_eq!(unchecked, [missing]);
        let incomplete = crate::wanted::incomplete(&db, &[outdated, missing]).await.unwrap();
        assert_eq!(incomplete.keys().copied().collect::<Vec<_>>(), [outdated]);
    }
}
