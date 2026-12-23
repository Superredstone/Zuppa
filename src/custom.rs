//! Artists, albums and songs added by hand, before MusicBrainz lists them. They sit in the usual tables with
//! `custom` set and a random UUID as `mbid`; only those rows can be edited or removed. `library::refresh` turns an album into the official one once listed;
//! an artist is linked to its official entry by the user (`link_artist`), as names alone are ambiguous.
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
    library::{TYPES, cached_tracklist, clock, image_error, insert_artist, match_files, move_image, review_below, settle_new_artist},
    metadata::{self, musicbrainz as mb, skyhook},
    render,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/artists/custom", post(add_artist))
        .route("/artists/{id}/edit", post(edit_artist))
        .route("/artists/{id}/link", get(link_results).post(link))
        .route("/artists/{id}/albums", post(add_album))
        .route("/albums/{id}/edit", post(edit_album))
        .route("/albums/{id}/remove", post(remove_album))
        .route("/albums/{id}/songs", post(add_song))
        .route("/albums/{id}/songs/{disc}/{position}/edit", post(edit_song))
        .route("/albums/{id}/songs/{disc}/{position}/remove", post(remove_song))
}

/// The trimmed text of a required field; None when blank.
fn required(s: &str) -> Option<&str> {
    Some(s.trim()).filter(|s| !s.is_empty())
}

/// A full date as `YYYY-MM-DD`; SQL compares release dates as text, so the zeros matter.
fn release_date(s: &str) -> Option<String> {
    chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok().map(|d| d.format("%Y-%m-%d").to_string())
}

/// "3:05" → 185000; blank → None.
fn length_ms(s: &str) -> Result<Option<i32>, &'static str> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    s.split_once(':')
        .and_then(|(m, s)| Some((m.parse::<u32>().ok()?, s.parse::<u32>().ok().filter(|s| *s < 60)?)))
        .and_then(|(m, s)| i32::try_from(m.checked_mul(60)?.checked_add(s)?.checked_mul(1000)?).ok())
        .map(Some)
        .ok_or("Write the length as minutes:seconds, like 3:05.")
}

/// A request turned down for a reason the user can act on; other errors are failures.
#[derive(Debug)]
pub(crate) struct Refused(&'static str);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Refused {}

pub(crate) fn refuse<T>(why: &'static str) -> anyhow::Result<T> {
    Err(Refused(why).into())
}

/// Turns the metadata source's 404 for an artist into a refusal: the id is wrong, not the source.
pub(crate) fn unknown_artist(e: anyhow::Error) -> anyhow::Error {
    let missing = e.chain().filter_map(|c| c.downcast_ref::<reqwest::Error>()).any(|r| r.status() == Some(reqwest::StatusCode::NOT_FOUND));
    if missing { Refused("The online music database has no artist with this MusicBrainz ID.").into() } else { e }
}

/// Answers a form: the page to go to, or the refusal shown inside the dialog.
pub(crate) fn answer(r: anyhow::Result<String>) -> Result<Response, AppError> {
    match r {
        Ok(to) => Ok(([("HX-Redirect", to)], "").into_response()),
        Err(e) => match e.downcast_ref::<Refused>() {
            Some(Refused(why)) => Ok(image_error(why)),
            None => Err(e.into()),
        },
    }
}

/// Marks an image as looked up and missing, so it is never requested; an uploaded one replaces it.
async fn no_image(tx: &mut sqlx::PgConnection, key: String) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO images (key) VALUES ($1)").bind(key).execute(tx).await?;
    Ok(())
}

#[derive(Deserialize)]
pub(crate) struct ArtistForm {
    pub(crate) name: String,
}

/// The checked name; `except` is the artist being edited (0 for a new one).
async fn check_artist<'a>(db: &PgPool, except: i64, f: &'a ArtistForm) -> anyhow::Result<&'a str> {
    let Some(name) = required(&f.name) else { return refuse("Enter a name.") };
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM artists WHERE id <> $2 AND norm_name(name) = norm_name($1) AND norm_name($1) <> '')")
        .bind(name)
        .bind(except)
        .fetch_one(db)
        .await?;
    if exists { refuse("An artist with this name is already in your library.") } else { Ok(name) }
}

async fn add_artist(_: User, State(s): State<AppState>, Form(f): Form<ArtistForm>) -> Result<Response, AppError> {
    answer(create_artist(&s.db, &f).await.map(|id| format!("/artists/{id}")))
}

/// Returns the new artist's id.
pub(crate) async fn create_artist(db: &PgPool, f: &ArtistForm) -> anyhow::Result<i64> {
    let name = check_artist(db, 0, f).await?;
    let mbid = Uuid::new_v4();
    let mut tx = db.begin().await?;
    let id: i64 = sqlx::query_scalar("INSERT INTO artists (mbid, name, sort_name, custom) VALUES ($1, $2, $2, true) RETURNING id")
        .bind(mbid)
        .bind(name)
        .fetch_one(&mut *tx)
        .await?;
    no_image(&mut tx, format!("artist:{mbid}")).await?;
    tx.commit().await?;
    match_files(db).await?;
    settle_new_artist(db, id, None).await?;
    Ok(id)
}

/// Keeps the accepted file matches of these albums through a rename: most were found by the old name.
/// Files still in review are left to be matched again.
async fn pin_files(tx: &mut sqlx::PgConnection, albums: &[i64], below: f32) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE files SET manual_release_group_id = release_group_id
         WHERE manual_release_group_id IS NULL AND release_group_id = ANY($1) AND match_confidence >= $2",
    )
    .bind(albums)
    .bind(below)
    .execute(tx)
    .await?;
    Ok(())
}

async fn edit_artist(_: User, State(s): State<AppState>, Path(id): Path<i64>, Form(f): Form<ArtistForm>) -> Result<Response, AppError> {
    answer(update_artist(&s.db, id, &f).await.map(|()| format!("/artists/{id}")))
}

pub(crate) async fn update_artist(db: &PgPool, id: i64, f: &ArtistForm) -> anyhow::Result<()> {
    let name = check_artist(db, id, f).await?;
    let below = review_below(db).await?;
    let mut tx = db.begin().await?;
    let done = sqlx::query("UPDATE artists SET name = $2, sort_name = $2 WHERE id = $1 AND custom").bind(id).bind(name).execute(&mut *tx).await?;
    if done.rows_affected() == 0 {
        return refuse("Only custom artists can be edited.");
    }
    let albums: Vec<i64> = sqlx::query_scalar("SELECT id FROM release_groups WHERE artist_id = $1").bind(id).fetch_all(&mut *tx).await?;
    pin_files(&mut tx, &albums, below).await?;
    tx.commit().await?;
    Ok(match_files(db).await?)
}

#[derive(Deserialize)]
struct LinkQuery {
    q: String,
}

#[derive(Template)]
#[template(path = "artist_link_results.html")]
struct LinkResults {
    id: i64,
    name: String,
    q: String,
    results: Vec<mb::Artist>,
}

/// Official artists found for the link dialog.
async fn link_results(_: User, State(s): State<AppState>, Path(id): Path<i64>, Query(f): Query<LinkQuery>) -> Result<Response, AppError> {
    let name = sqlx::query_scalar("SELECT name FROM artists WHERE id = $1").bind(id).fetch_one(&s.db).await?;
    let Some(q) = required(&f.q) else { return Ok(image_error("Enter a name.")) };
    let found = if metadata::use_skyhook(&s.db).await? { skyhook::search_artists(q).await } else { mb::search_artists(q).await };
    match found {
        Ok(results) => render(LinkResults { id, name, q: q.to_owned(), results }),
        Err(e) => {
            tracing::warn!("searching artists to link: {e:#}");
            Ok(image_error("The search failed. Try again later."))
        }
    }
}

#[derive(Deserialize)]
struct LinkForm {
    mbid: Uuid,
}

async fn link(_: User, State(s): State<AppState>, Path(id): Path<i64>, Form(f): Form<LinkForm>) -> Result<Response, AppError> {
    answer(link_artist(&s.db, id, f.mbid).await.map(|id| format!("/artists/{id}")))
}

const NOT_CUSTOM: &str = "Only custom artists can be linked to an official one.";
const UNAVAILABLE: &str = "Could not load the official artist. Try again later.";

/// Merges a custom artist into the official one `mbid`, added first if needed; returns the official artist's id.
/// An album listed under both with the same type, title and year becomes one; the others move over as custom albums.
pub(crate) async fn link_artist(db: &PgPool, id: i64, mbid: Uuid) -> anyhow::Result<i64> {
    let custom: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM artists WHERE id = $1 AND custom)").bind(id).fetch_one(db).await?;
    if !custom {
        return refuse(NOT_CUSTOM);
    }
    let (official, new) = match insert_artist(db, mbid).await {
        Ok(added) => added,
        Err(e) if e.is::<Refused>() => return Err(e),
        Err(e) => {
            tracing::warn!("linking to artist {mbid}: {e:#}");
            return Err(e.context(Refused(UNAVAILABLE)));
        }
    };
    merge_artist(db, id, official, mbid, new).await
}

/// `link_artist` once the official artist is saved; `new` when it was just added.
async fn merge_artist(db: &PgPool, id: i64, official: i64, mbid: Uuid, new: bool) -> anyhow::Result<i64> {
    // A new one takes the custom artist's folder, profiles and tags, not those it was added with.
    // Saved before anything else can fail: on a retry the official artist is no longer new.
    if new {
        sqlx::query(
            "WITH taken AS (
                 UPDATE artists o SET quality_profile_id = c.quality_profile_id, metadata_profile_id = c.metadata_profile_id, root_folder_id = c.root_folder_id
                 FROM artists c WHERE o.id = $2 AND NOT o.custom AND c.id = $1 AND c.custom RETURNING o.id)
             DELETE FROM artist_tags t USING taken WHERE t.artist_id = taken.id",
        )
        .bind(id)
        .bind(official)
        .execute(db)
        .await?;
    }
    // The year tells self-titled albums apart, and SkyHook leaves some out.
    let undated: Vec<(i64, Uuid)> = sqlx::query_as(
        "SELECT DISTINCT o.id, o.mbid FROM release_groups c
         JOIN release_groups o ON o.primary_type = c.primary_type AND norm_name(o.title) = norm_name(c.title)
         WHERE c.artist_id = $1 AND o.artist_id = $2 AND o.first_release_date = ''",
    )
    .bind(id)
    .bind(official)
    .fetch_all(db)
    .await?;
    for (album, gid) in undated {
        let date = match metadata::release_group_date(db, &gid).await {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!("release date of {gid}: {e:#}");
                return Err(e.context(Refused(UNAVAILABLE)));
            }
        };
        sqlx::query("UPDATE release_groups SET first_release_date = $2 WHERE id = $1").bind(album).bind(date).execute(db).await?;
    }

    let below = review_below(db).await?;
    let mut tx = db.begin().await?;
    let old: Option<Uuid> = sqlx::query_scalar(
        "UPDATE artists o SET monitor_new = o.monitor_new OR c.monitor_new
         FROM artists c WHERE o.id = $2 AND NOT o.custom AND c.id = $1 AND c.custom RETURNING c.mbid",
    )
    .bind(id)
    .bind(official)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(old) = old else { return refuse(NOT_CUSTOM) };
    move_image(&mut tx, "artist", old, mbid).await?;
    let albums: Vec<(i64, Uuid)> = sqlx::query_as("SELECT id, mbid FROM release_groups WHERE artist_id = $1 ORDER BY id").bind(id).fetch_all(&mut *tx).await?;
    // The official name may differ from the typed one.
    pin_files(&mut tx, &albums.iter().map(|a| a.0).collect::<Vec<_>>(), below).await?;
    let mut merged = Vec::new();
    for (album, cover) in albums {
        let same: Option<(i64, Uuid)> = sqlx::query_as(
            "SELECT o.id, o.mbid FROM release_groups c
             JOIN release_groups o ON o.primary_type = c.primary_type AND norm_name(o.title) = norm_name(c.title) AND norm_name(c.title) <> ''
                  AND left(o.first_release_date, 4) IN (left(c.first_release_date, 4), '')
             WHERE c.id = $1 AND o.artist_id = $2 AND o.id <> ALL($3)
             ORDER BY o.first_release_date = '', o.id LIMIT 1",
        )
        .bind(album)
        .bind(official)
        .bind(&merged)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((to, gid)) = same else { continue };
        merged.push(to);
        for sql in [
            "UPDATE release_groups o SET monitored = o.monitored OR c.monitored FROM release_groups c WHERE c.id = $1 AND o.id = $2",
            "UPDATE files SET manual_release_group_id = $2 WHERE manual_release_group_id = $1",
            "UPDATE downloads SET release_group_id = $2 WHERE release_group_id = $1",
            // Typed songs stay until the source has a tracklist, as in `library::adopt_custom`.
            "UPDATE tracks SET release_group_id = $2 WHERE release_group_id = $1 AND NOT EXISTS (SELECT 1 FROM tracks WHERE release_group_id = $2)",
        ] {
            sqlx::query(sql).bind(album).bind(to).execute(&mut *tx).await?;
        }
        move_image(&mut tx, "cover", cover, gid).await?;
        sqlx::query("DELETE FROM release_groups WHERE id = $1").bind(album).execute(&mut *tx).await?;
    }
    sqlx::query("UPDATE release_groups SET artist_id = $2 WHERE artist_id = $1").bind(id).bind(official).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO artist_tags SELECT $2, tag_id FROM artist_tags WHERE artist_id = $1 ON CONFLICT DO NOTHING")
        .bind(id)
        .bind(official)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM artists WHERE id = $1").bind(id).execute(&mut *tx).await?;
    tx.commit().await?;
    match_files(db).await?;
    Ok(official)
}

#[derive(Deserialize, sqlx::FromRow)]
pub(crate) struct AlbumForm {
    pub(crate) title: String,
    pub(crate) kind: String,
    pub(crate) date: String,
}

/// The checked title and date; `except` is the album being edited (0 for a new one).
async fn check_album<'a>(db: &PgPool, artist: i64, except: i64, f: &'a AlbumForm) -> anyhow::Result<(&'a str, String)> {
    let Some(title) = required(&f.title) else { return refuse("Enter a title.") };
    if !TYPES.contains(&f.kind.as_str()) {
        return refuse("Pick a type: Album, EP or Single.");
    }
    let Some(date) = release_date(&f.date) else { return refuse("Enter the release date as YYYY-MM-DD.") };
    // The year keeps a second self-titled album possible; an undated one may be the same album.
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM release_groups WHERE artist_id = $1 AND id <> $5 AND primary_type = $3
             AND left(first_release_date, 4) IN (left($4, 4), '') AND norm_name(title) = norm_name($2) AND norm_name($2) <> '')",
    )
    .bind(artist)
    .bind(title)
    .bind(&f.kind)
    .bind(&date)
    .bind(except)
    .fetch_one(db)
    .await?;
    if exists { refuse("This artist already has that album.") } else { Ok((title, date)) }
}

async fn add_album(_: User, State(s): State<AppState>, Path(artist): Path<i64>, Form(f): Form<AlbumForm>) -> Result<Response, AppError> {
    answer(create_album(&s.db, artist, &f).await.map(|id| format!("/albums/{id}")))
}

/// Adds a monitored album to any artist; returns its id.
pub(crate) async fn create_album(db: &PgPool, artist: i64, f: &AlbumForm) -> anyhow::Result<i64> {
    let known: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM artists WHERE id = $1)").bind(artist).fetch_one(db).await?;
    if !known {
        return refuse("There is no artist with this id.");
    }
    let (title, date) = check_album(db, artist, 0, f).await?;
    let mbid = Uuid::new_v4();
    let mut tx = db.begin().await?;
    // tracks_fetched: there is no tracklist to ask a source for.
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO release_groups (mbid, artist_id, title, primary_type, first_release_date, monitored, tracks_fetched, custom)
         VALUES ($1, $2, $3, $4, $5, true, true, true) RETURNING id",
    )
    .bind(mbid)
    .bind(artist)
    .bind(title)
    .bind(&f.kind)
    .bind(&date)
    .fetch_one(&mut *tx)
    .await?;
    no_image(&mut tx, format!("cover:{mbid}")).await?;
    tx.commit().await?;
    match_files(db).await?;
    Ok(id)
}

async fn edit_album(_: User, State(s): State<AppState>, Path(id): Path<i64>, Form(f): Form<AlbumForm>) -> Result<Response, AppError> {
    answer(update_album(&s.db, id, &f).await.map(|()| format!("/albums/{id}")))
}

const NOT_CUSTOM_ALBUM: &str = "Only custom albums can be changed: this one is official or was removed.";

/// A custom album's current values.
pub(crate) async fn album(db: &PgPool, id: i64) -> anyhow::Result<AlbumForm> {
    sqlx::query_as("SELECT title, primary_type AS kind, first_release_date AS date FROM release_groups WHERE id = $1 AND custom")
        .bind(id)
        .fetch_optional(db)
        .await?
        .map_or_else(|| refuse(NOT_CUSTOM_ALBUM), Ok)
}

pub(crate) async fn update_album(db: &PgPool, id: i64, f: &AlbumForm) -> anyhow::Result<()> {
    let current: Option<(i64, String)> =
        sqlx::query_as("SELECT artist_id, title FROM release_groups WHERE id = $1 AND custom").bind(id).fetch_optional(db).await?;
    let Some((artist, old)) = current else { return refuse(NOT_CUSTOM_ALBUM) };
    let (title, date) = check_album(db, artist, id, f).await?;
    let below = review_below(db).await?;
    let mut tx = db.begin().await?;
    // `custom` again: a refresh may have made it official since.
    let done = sqlx::query("UPDATE release_groups SET title = $2, primary_type = $3, first_release_date = $4 WHERE id = $1 AND custom")
        .bind(id)
        .bind(title)
        .bind(&f.kind)
        .bind(&date)
        .execute(&mut *tx)
        .await?;
    if done.rows_affected() == 0 {
        return refuse(NOT_CUSTOM_ALBUM);
    }
    if old != title {
        pin_files(&mut tx, &[id], below).await?;
    }
    tx.commit().await?;
    Ok(match_files(db).await?)
}

/// The page asks before removing, so this also drops a download in progress.
async fn remove_album(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let artist = delete_album(&s.db, id, true).await?;
    Ok(Redirect::to(&artist.map_or(format!("/albums/{id}"), |a| format!("/artists/{a}"))).into_response())
}

/// Removes a custom album, without `force` only if no download of it is unfinished; returns its artist, None if
/// nothing was removed. Its files stay on disk and become unmatched.
async fn delete_album(db: &PgPool, id: i64, force: bool) -> anyhow::Result<Option<i64>> {
    let artist = sqlx::query_scalar(
        "DELETE FROM release_groups r WHERE id = $1 AND custom
           AND ($2 OR NOT EXISTS (SELECT 1 FROM downloads d WHERE d.release_group_id = r.id AND d.state NOT IN ('imported', 'failed')))
         RETURNING artist_id",
    )
    .bind(id)
    .bind(force)
    .fetch_optional(db)
    .await?;
    if artist.is_some() {
        match_files(db).await?;
    }
    Ok(artist)
}

/// For callers that can't ask the user first.
pub(crate) async fn delete_idle_album(db: &PgPool, id: i64) -> anyhow::Result<()> {
    if delete_album(db, id, false).await?.is_some() {
        return Ok(());
    }
    album(db, id).await?;
    refuse("This album has a download that is running or waiting for the user. Finish or remove it on the Downloads page first.")
}

/// For callers that can't ask the user first: only an artist without albums goes.
pub(crate) async fn delete_empty_artist(db: &PgPool, id: i64) -> anyhow::Result<()> {
    let done = sqlx::query("DELETE FROM artists a WHERE id = $1 AND custom AND NOT EXISTS (SELECT 1 FROM release_groups r WHERE r.artist_id = a.id)")
        .bind(id)
        .execute(db)
        .await?;
    if done.rows_affected() > 0 {
        return Ok(());
    }
    let custom: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM artists WHERE id = $1 AND custom)").bind(id).fetch_one(db).await?;
    refuse(if custom { "This artist still has albums. Remove them first." } else { "Only custom artists can be removed." })
}

#[derive(Deserialize)]
pub(crate) struct SongForm {
    pub(crate) disc: i32,
    pub(crate) position: i32,
    pub(crate) title: String,
    pub(crate) length: String,
}

const SONG_TAKEN: &str = "That disc and number is already used.";

impl SongForm {
    /// The checked title and length.
    fn check(&self) -> anyhow::Result<(&str, Option<i32>)> {
        let Some(title) = required(&self.title) else { return refuse("Enter a title.") };
        if self.disc < 1 || self.position < 1 {
            return refuse("Disc and number start at 1.");
        }
        Ok((title, length_ms(&self.length).map_err(Refused)?))
    }
}

/// A song added by hand, for the album page's edit form.
#[derive(sqlx::FromRow)]
pub(crate) struct Song {
    pub(crate) disc: i32,
    pub(crate) position: i32,
    pub(crate) title: String,
    length_ms: Option<i32>,
}

impl Song {
    pub(crate) fn length(&self) -> String {
        self.length_ms.map(|ms| clock(ms / 1000)).unwrap_or_default()
    }
}

pub(crate) async fn songs(db: &PgPool, album: i64) -> Result<Vec<Song>, sqlx::Error> {
    sqlx::query_as("SELECT disc, position, title, length_ms FROM tracks WHERE release_group_id = $1 AND custom").bind(album).fetch_all(db).await
}

async fn add_song(_: User, State(s): State<AppState>, Path(id): Path<i64>, Form(f): Form<SongForm>) -> Result<Response, AppError> {
    answer(create_song(&s.db, id, &f).await.map(|()| format!("/albums/{id}")))
}

/// Stores the album's official tracklist if that hasn't happened yet.
pub(crate) async fn load_tracklist(db: &PgPool, album: i64) -> anyhow::Result<()> {
    let mbid: Option<String> = sqlx::query_scalar("SELECT mbid::text FROM release_groups WHERE id = $1").bind(album).fetch_optional(db).await?;
    let Some(mbid) = mbid else { return refuse("There is no album with this id.") };
    if let Err(e) = cached_tracklist(db, album, &mbid).await {
        tracing::warn!("tracklist for {mbid}: {e:#}");
        return Err(e.context(Refused("Could not load the album's tracklist. Try again later.")));
    }
    Ok(())
}

/// Adds a song to any album's tracklist.
pub(crate) async fn create_song(db: &PgPool, id: i64, f: &SongForm) -> anyhow::Result<()> {
    let (title, length) = f.check()?;
    // The official songs first, so a number they use is refused here instead of hiding the official one later.
    load_tracklist(db, id).await?;
    let added = sqlx::query(
        "INSERT INTO tracks (release_group_id, disc, position, title, recording_id, length_ms, custom)
         VALUES ($1, $2, $3, $4, $5, $6, true) ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(f.disc)
    .bind(f.position)
    .bind(title)
    .bind(Uuid::new_v4().to_string())
    .bind(length)
    .execute(db)
    .await?
    .rows_affected();
    if added == 0 { refuse(SONG_TAKEN) } else { Ok(()) }
}

async fn edit_song(
    _: User,
    State(s): State<AppState>,
    Path((id, disc, position)): Path<(i64, i32, i32)>,
    Form(f): Form<SongForm>,
) -> Result<Response, AppError> {
    answer(update_song(&s.db, id, (disc, position), &f).await.map(|()| format!("/albums/{id}")))
}

pub(crate) const NOT_CUSTOM_SONG: &str = "Only custom songs can be changed: this one is official or was removed.";

/// Saves the custom song now at `at` (disc, number).
pub(crate) async fn update_song(db: &PgPool, album: i64, at: (i32, i32), f: &SongForm) -> anyhow::Result<()> {
    let (title, length) = f.check()?;
    let done = sqlx::query(
        "UPDATE tracks SET disc = $4, position = $5, title = $6, length_ms = $7
         WHERE release_group_id = $1 AND disc = $2 AND position = $3 AND custom",
    )
    .bind(album)
    .bind(at.0)
    .bind(at.1)
    .bind(f.disc)
    .bind(f.position)
    .bind(title)
    .bind(length)
    .execute(db)
    .await;
    match done {
        Ok(d) if d.rows_affected() == 0 => refuse(NOT_CUSTOM_SONG),
        Ok(_) => Ok(()),
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => refuse(SONG_TAKEN),
        Err(e) => Err(e.into()),
    }
}

async fn remove_song(_: User, State(s): State<AppState>, Path((id, disc, position)): Path<(i64, i32, i32)>) -> Result<Response, AppError> {
    delete_song(&s.db, id, (disc, position)).await?;
    Ok(Redirect::to(&format!("/albums/{id}")).into_response())
}

/// Takes the custom song at `at` (disc, number) off the tracklist, false if there is none; its file stays.
pub(crate) async fn delete_song(db: &PgPool, album: i64, at: (i32, i32)) -> Result<bool, sqlx::Error> {
    let done = sqlx::query("DELETE FROM tracks WHERE release_group_id = $1 AND disc = $2 AND position = $3 AND custom")
        .bind(album)
        .bind(at.0)
        .bind(at.1)
        .execute(db)
        .await?;
    Ok(done.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_artist_is_refused_but_an_outage_is_not() {
        let answered = |status: u16| {
            let res = axum::http::Response::builder().status(status).body("").unwrap();
            anyhow::Error::from(reqwest::Response::from(res).error_for_status().unwrap_err())
        };
        assert!(unknown_artist(answered(404)).is::<Refused>());
        assert!(unknown_artist(answered(503)).is::<reqwest::Error>());
    }

    /// The dialog shows the friendly text, while the cause still tells the REST API what failed.
    #[test]
    fn unavailable_keeps_its_cause() {
        let e = anyhow::Error::from(sqlx::Error::PoolClosed).context(Refused("Try again later."));
        assert!(e.chain().any(|c| c.is::<sqlx::Error>()));
        assert!(answer(Err(e)).is_ok());
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn linking_keeps_tags(db: PgPool) {
        let official = Uuid::new_v4();
        let ids: Vec<i64> = sqlx::query_scalar(
            "INSERT INTO artists (mbid, name, sort_name, custom) VALUES (gen_random_uuid(), 'A', 'A', true), ($1, 'A', 'A', false) RETURNING id",
        )
        .bind(official)
        .fetch_all(&db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO tags (id, label) VALUES (1, 'a'), (2, 'b')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO artist_tags VALUES ($1, 1), ($2, 2)").bind(ids[0]).bind(ids[1]).execute(&db).await.unwrap();
        assert_eq!(link_artist(&db, ids[0], official).await.unwrap(), ids[1]);
        let tags: Vec<(i64, i64)> = sqlx::query_as("SELECT artist_id, tag_id FROM artist_tags ORDER BY tag_id").fetch_all(&db).await.unwrap();
        assert_eq!(tags, [(ids[1], 1), (ids[1], 2)]);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn linking_again_after_a_failure_keeps_the_settings(db: PgPool) {
        let mbid = Uuid::new_v4();
        for sql in [
            "INSERT INTO root_folders (id, name, path) VALUES (50, 'Custom', '/custom')",
            "INSERT INTO quality_profiles (id, name, format_ids) VALUES (50, 'Custom', '{}')",
            "INSERT INTO metadata_profiles (id, name, types, exclude) VALUES (50, 'Custom', '{Album}', '{}')",
            "INSERT INTO artists (id, mbid, name, sort_name, custom, root_folder_id, quality_profile_id, metadata_profile_id)
             VALUES (50, gen_random_uuid(), 'A', 'A', true, 50, 50, 50)",
            "INSERT INTO tags (id, label) VALUES (1, 'custom'), (2, 'automatic')",
            // Fails the merge at its last step.
            "CREATE FUNCTION fail() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RAISE EXCEPTION ''down''; END'",
            "CREATE TRIGGER fail BEFORE DELETE ON artists EXECUTE FUNCTION fail()",
        ] {
            sqlx::query(sql).execute(&db).await.unwrap();
        }
        sqlx::query("INSERT INTO artists (id, mbid, name, sort_name) VALUES (51, $1, 'A', 'A')").bind(mbid).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO artist_tags VALUES (50, 1), (51, 2)").execute(&db).await.unwrap();

        assert!(merge_artist(&db, 50, 51, mbid, true).await.is_err());
        sqlx::query("DROP TRIGGER fail ON artists").execute(&db).await.unwrap();
        assert_eq!(link_artist(&db, 50, mbid).await.unwrap(), 51);
        let kept: Vec<(i64, i64, i64, i64)> =
            sqlx::query_as("SELECT root_folder_id, quality_profile_id, metadata_profile_id, t.tag_id FROM artists a JOIN artist_tags t ON t.artist_id = a.id")
                .fetch_all(&db)
                .await
                .unwrap();
        assert_eq!(kept, [(50, 50, 50, 1)]);
    }

    #[test]
    fn required_trims_and_rejects_blank() {
        assert_eq!(required("  Sigur Rós "), Some("Sigur Rós"));
        assert_eq!(required("   "), None);
    }

    #[test]
    fn release_date_needs_a_full_valid_date() {
        assert_eq!(release_date("2026-12-24").as_deref(), Some("2026-12-24"));
        assert_eq!(release_date("2026-1-2").as_deref(), Some("2026-01-02"));
        assert_eq!(release_date("2026-02-30"), None);
        assert_eq!(release_date(""), None);
    }

    #[test]
    fn length_is_optional_minutes_and_seconds() {
        assert_eq!(length_ms(""), Ok(None));
        assert_eq!(length_ms("3:05"), Ok(Some(185_000)));
        for bad in ["3:75", "3", "-1:00", "x:10", "99999999:00"] {
            assert!(length_ms(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn edited_length_shows_as_typed() {
        for typed in ["3:05", "0:09", "75:00"] {
            let ms = length_ms(typed).unwrap().unwrap();
            assert_eq!(clock(ms / 1000), typed);
        }
    }
}
