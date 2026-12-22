//! Artists, albums and songs added by hand, before MusicBrainz lists them. They sit in the usual tables with
//! `custom` set and a random UUID as `mbid`; `library::refresh` turns an album into the official one once listed.
use axum::{
    Form, Router,
    extract::{Path, State},
    response::{IntoResponse, Redirect, Response},
    routing::post,
};
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    AppError, AppState,
    auth::User,
    library::{TYPES, cached_tracklist, image_error, match_files},
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/artists/custom", post(add_artist))
        .route("/artists/{id}/albums", post(add_album))
        .route("/albums/{id}/remove", post(remove_album))
        .route("/albums/{id}/songs", post(add_song))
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

fn hx_redirect(to: String) -> Response {
    ([("HX-Redirect", to)], "").into_response()
}

/// Marks an image as looked up and missing, so it is never requested; an uploaded one replaces it.
async fn no_image(tx: &mut sqlx::PgConnection, key: String) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO images (key) VALUES ($1)").bind(key).execute(tx).await?;
    Ok(())
}

#[derive(Deserialize)]
struct ArtistForm {
    name: String,
}

async fn add_artist(_: User, State(s): State<AppState>, Form(f): Form<ArtistForm>) -> Result<Response, AppError> {
    let Some(name) = required(&f.name) else { return Ok(image_error("Enter a name.")) };
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM artists WHERE norm_name(name) = norm_name($1) AND norm_name($1) <> '')")
            .bind(name)
            .fetch_one(&s.db)
            .await?;
    if exists {
        return Ok(image_error("An artist with this name is already in your library."));
    }
    let mbid = Uuid::new_v4();
    let mut tx = s.db.begin().await?;
    let id: i64 = sqlx::query_scalar("INSERT INTO artists (mbid, name, sort_name, custom) VALUES ($1, $2, $2, true) RETURNING id")
        .bind(mbid)
        .bind(name)
        .fetch_one(&mut *tx)
        .await?;
    no_image(&mut tx, format!("artist:{mbid}")).await?;
    tx.commit().await?;
    match_files(&s.db).await?;
    Ok(hx_redirect(format!("/artists/{id}")))
}

#[derive(Deserialize)]
struct AlbumForm {
    title: String,
    kind: String,
    date: String,
}

/// Adds a monitored album to any artist.
async fn add_album(_: User, State(s): State<AppState>, Path(artist): Path<i64>, Form(f): Form<AlbumForm>) -> Result<Response, AppError> {
    let Some(title) = required(&f.title) else { return Ok(image_error("Enter a title.")) };
    if !TYPES.contains(&f.kind.as_str()) {
        return Ok(image_error("Pick a type."));
    }
    let Some(date) = release_date(&f.date) else { return Ok(image_error("Enter the release date.")) };
    // The year keeps a second self-titled album possible; an undated one may be the same album.
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM release_groups WHERE artist_id = $1 AND primary_type = $3 AND left(first_release_date, 4) IN (left($4, 4), '')
             AND norm_name(title) = norm_name($2) AND norm_name($2) <> '')",
    )
    .bind(artist)
    .bind(title)
    .bind(&f.kind)
    .bind(&date)
    .fetch_one(&s.db)
    .await?;
    if exists {
        return Ok(image_error("This artist already has that album."));
    }
    let mbid = Uuid::new_v4();
    let mut tx = s.db.begin().await?;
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
    match_files(&s.db).await?;
    Ok(hx_redirect(format!("/albums/{id}")))
}

/// Removes a custom album; its files stay on disk and become unmatched.
async fn remove_album(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let artist: Option<i64> =
        sqlx::query_scalar("DELETE FROM release_groups WHERE id = $1 AND custom RETURNING artist_id").bind(id).fetch_optional(&s.db).await?;
    if artist.is_some() {
        match_files(&s.db).await?;
    }
    Ok(Redirect::to(&artist.map_or(format!("/albums/{id}"), |a| format!("/artists/{a}"))).into_response())
}

#[derive(Deserialize)]
struct SongForm {
    disc: i32,
    position: i32,
    title: String,
    length: String,
}

/// Adds a song to any album's tracklist.
async fn add_song(_: User, State(s): State<AppState>, Path(id): Path<i64>, Form(f): Form<SongForm>) -> Result<Response, AppError> {
    let Some(title) = required(&f.title) else { return Ok(image_error("Enter a title.")) };
    if f.disc < 1 || f.position < 1 {
        return Ok(image_error("Disc and number start at 1."));
    }
    let length = match length_ms(&f.length) {
        Ok(l) => l,
        Err(e) => return Ok(image_error(e)),
    };
    let mbid: String = sqlx::query_scalar("SELECT mbid::text FROM release_groups WHERE id = $1").bind(id).fetch_one(&s.db).await?;
    // The official songs first, so a number they use is refused here instead of hiding the official one later.
    if let Err(e) = cached_tracklist(&s.db, id, &mbid).await {
        tracing::warn!("tracklist for {mbid}: {e:#}");
        return Ok(image_error("Could not load the album's tracklist. Try again later."));
    }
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
    .execute(&s.db)
    .await?
    .rows_affected();
    if added == 0 {
        return Ok(image_error("That disc and number is already used."));
    }
    Ok(hx_redirect(format!("/albums/{id}")))
}

/// Takes a custom song off the tracklist; its file stays.
async fn remove_song(_: User, State(s): State<AppState>, Path((id, disc, position)): Path<(i64, i32, i32)>) -> Result<Response, AppError> {
    sqlx::query("DELETE FROM tracks WHERE release_group_id = $1 AND disc = $2 AND position = $3 AND custom")
        .bind(id)
        .bind(disc)
        .bind(position)
        .execute(&s.db)
        .await?;
    Ok(Redirect::to(&format!("/albums/{id}")).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
