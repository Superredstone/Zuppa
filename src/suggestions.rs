//! Artists to add: those similar to the monitored ones, from the sources in `similar`. The answers are kept in
//! the database and renewed in the background, so the page never waits for a source.
use askama::Template;
use axum::{
    Form, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

use crate::{
    AppError, AppState,
    auth::User,
    library::{detached, setting},
    profiles::Choices,
    render,
    similar::{self, SOURCES, Similar, Song},
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/suggestions", get(page))
        .route("/suggestions/{mbid}", post(hide))
        .route("/artists/{id}/similar", get(similar_to))
        .route("/artists/{id}/top-songs", get(top_songs))
}

/// SQL: whether artist `a` counts for suggestions. Custom ones have an ID no source knows.
macro_rules! counts {
    () => {
        "NOT a.custom AND (a.monitor_new OR EXISTS (SELECT 1 FROM release_groups r WHERE r.artist_id = a.id AND r.monitored))"
    };
}

/// Settings key: "on" lets Zuppa ask the sources. Off by default, as it tells them which artists the user has.
pub(crate) const ENABLED: &str = "suggestions.enabled";

pub(crate) async fn enabled(db: &PgPool) -> Result<bool, sqlx::Error> {
    Ok(setting(db, ENABLED).await?.as_deref() == Some("on"))
}

/// While turned on, asks the sources about monitored artists: new ones within a minute, the others every 7 days.
pub fn start(db: PgPool) {
    tokio::spawn(async move {
        loop {
            let failed = fetch_due(&db).await.unwrap_or_else(|e| {
                tracing::warn!("Similar artists: {e:#}");
                true
            });
            tokio::time::sleep(Duration::from_secs(if failed { 600 } else { 60 })).await;
        }
    });
}

async fn due(db: &PgPool, source: &str) -> Result<Vec<(i64, Uuid)>, sqlx::Error> {
    sqlx::query_as(concat!(
        "SELECT a.id, a.mbid FROM artists a LEFT JOIN similar_fetches f ON f.artist_id = a.id AND f.source = $1
         WHERE (f.fetched_at IS NULL OR f.fetched_at < now() - interval '7 days') AND ",
        counts!(),
        " ORDER BY f.fetched_at NULLS FIRST, a.id"
    ))
    .bind(source)
    .fetch_all(db)
    .await
}

/// True if a source failed for some artists, which stay due.
async fn fetch_due(db: &PgPool) -> anyhow::Result<bool> {
    let mut any_failed = false;
    for (source, label) in SOURCES {
        let (due, mut failed, mut last) = (due(db, source).await?, 0, None);
        for (artist, mbid) in &due {
            // Checked each time, so turning it off stops a run.
            if !enabled(db).await? {
                return Ok(false);
            }
            match similar::fetch(source, db, mbid).await {
                Ok(found) => store(db, *artist, source, &found).await?,
                Err(e) => {
                    failed += 1;
                    last = Some(e);
                }
            }
            // Well under Deezer's limit of 50 requests in 5 seconds.
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        if let Some(e) = last {
            tracing::warn!("Similar artists from {label}: {failed} of {} lookups failed, trying again in 10 minutes: {e:#}", due.len());
            any_failed = true;
        }
    }
    Ok(any_failed)
}

/// Replaces what `source` said about the artist.
async fn store(db: &PgPool, artist: i64, source: &str, found: &[Similar]) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    // The artist may have been removed during the lookup.
    if sqlx::query("SELECT 1 FROM artists WHERE id = $1 FOR KEY SHARE").bind(artist).fetch_optional(&mut *tx).await?.is_none() {
        return Ok(());
    }
    sqlx::query("DELETE FROM similar_artists WHERE artist_id = $1 AND source = $2").bind(artist).bind(source).execute(&mut *tx).await?;
    for (i, s) in found.iter().enumerate() {
        // Two entries of a source can be the same MusicBrainz artist: the first, closer one stays.
        sqlx::query("INSERT INTO similar_artists (artist_id, source, mbid, name, position) VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING")
            .bind(artist)
            .bind(source)
            .bind(s.mbid)
            .bind(&s.name)
            .bind(i as i32)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("INSERT INTO similar_fetches (artist_id, source) VALUES ($1, $2) ON CONFLICT (artist_id, source) DO UPDATE SET fetched_at = now()")
        .bind(artist)
        .bind(source)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

#[derive(sqlx::FromRow)]
struct Suggestion {
    mbid: String,
    name: String,
    /// The monitored artists it is similar to, closest first.
    because_ids: Vec<i64>,
    because_names: Vec<String>,
}

impl Suggestion {
    /// (id, name) of the first artists it is similar to.
    fn because(&self) -> impl Iterator<Item = (&i64, &String)> {
        self.because_ids.iter().zip(&self.because_names).take(SHOWN)
    }

    fn more(&self) -> usize {
        self.because_ids.len().saturating_sub(SHOWN)
    }
}

/// How many of the similar artists a card names.
const SHOWN: usize = 3;

/// The best suggestions, or those the user hid: the more monitored artists point to one, the higher it is.
async fn suggestions(db: &PgPool, hidden: bool) -> Result<Vec<Suggestion>, sqlx::Error> {
    sqlx::query_as(concat!(
        "SELECT s.mbid::text AS mbid, min(s.name) AS name,
                array_agg(a.id ORDER BY s.position, a.id) AS because_ids, array_agg(a.name ORDER BY s.position, a.id) AS because_names
         FROM (SELECT artist_id, mbid, min(name) AS name, min(position) AS position FROM similar_artists GROUP BY artist_id, mbid) s
         JOIN artists a ON a.id = s.artist_id
         WHERE NOT EXISTS (SELECT 1 FROM artists x WHERE x.mbid = s.mbid)
           AND EXISTS (SELECT 1 FROM hidden_suggestions h WHERE h.mbid = s.mbid) = $1 AND ",
        counts!(),
        " GROUP BY s.mbid ORDER BY count(*) DESC, avg(s.position), min(s.name) LIMIT 60"
    ))
    .bind(hidden)
    .fetch_all(db)
    .await
}

struct List {
    shown: Vec<Suggestion>,
    hidden: Vec<Suggestion>,
    /// Monitored artists, and how many of them some source has not answered for yet.
    monitored: i64,
    waiting: i64,
}

async fn list(db: &PgPool) -> Result<List, sqlx::Error> {
    let keys: Vec<&str> = SOURCES.iter().map(|s| s.0).collect();
    let (monitored, waiting) = sqlx::query_as(concat!(
        "SELECT count(*), count(*) FILTER (WHERE (SELECT count(*) FROM similar_fetches f WHERE f.artist_id = a.id AND f.source = ANY($1)) < cardinality($1))
         FROM artists a WHERE ",
        counts!()
    ))
    .bind(keys)
    .fetch_one(db)
    .await?;
    Ok(List { shown: suggestions(db, false).await?, hidden: suggestions(db, true).await?, monitored, waiting })
}

#[derive(Template)]
#[template(path = "suggestions.html")]
struct SuggestionsPage {
    user: Option<User>,
    enabled: bool,
    list: List,
    sources: String,
    profiles: Choices,
}

async fn page(user: User, State(s): State<AppState>) -> Result<Response, AppError> {
    let sources = SOURCES.iter().map(|s| s.1).collect::<Vec<_>>().join(", ");
    render(SuggestionsPage { user: Some(user), enabled: enabled(&s.db).await?, list: list(&s.db).await?, sources, profiles: Choices::load(&s.db).await? })
}

#[derive(Template)]
#[template(path = "suggestions_list.html")]
struct SuggestionsList {
    list: List,
}

#[derive(Deserialize)]
struct Hide {
    hidden: bool,
}

/// Hides a suggestion, or shows a hidden one again.
async fn hide(_: User, State(s): State<AppState>, Path(mbid): Path<Uuid>, Form(f): Form<Hide>) -> Result<Response, AppError> {
    let q = if f.hidden { "INSERT INTO hidden_suggestions VALUES ($1) ON CONFLICT DO NOTHING" } else { "DELETE FROM hidden_suggestions WHERE mbid = $1" };
    sqlx::query(q).bind(mbid).execute(&s.db).await?;
    render(SuggestionsList { list: list(&s.db).await? })
}

#[derive(sqlx::FromRow)]
struct SimilarRow {
    mbid: String,
    name: String,
    /// Its id, if it is in the library.
    added: Option<i64>,
}

#[derive(Template)]
#[template(path = "artist_similar.html")]
struct SimilarList {
    id: i64,
    artists: Vec<SimilarRow>,
    failed: bool,
}

const NOT_ASKABLE: (StatusCode, &str) = (StatusCode::NOT_FOUND, "Suggestions are off, or this artist has none.");

/// The ID to ask the sources about; None for custom artists and while suggestions are off.
async fn askable(db: &PgPool, id: i64) -> Result<Option<Uuid>, sqlx::Error> {
    if !enabled(db).await? {
        return Ok(None);
    }
    sqlx::query_scalar("SELECT mbid FROM artists WHERE id = $1 AND NOT custom").bind(id).fetch_optional(db).await
}

/// Artists similar to one artist, monitored or not; sources without a recent answer are asked now.
async fn similar_to(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let Some(mbid) = askable(&s.db, id).await? else { return Ok(NOT_ASKABLE.into_response()) };
    let db = s.db.clone();
    let failed = detached(async move { ask_now(&db, id, &mbid).await }).await?;
    let artists: Vec<SimilarRow> = sqlx::query_as(
        "SELECT s.mbid::text AS mbid, min(s.name) AS name, min(a.id) AS added
         FROM similar_artists s LEFT JOIN artists a ON a.mbid = s.mbid
         WHERE s.artist_id = $1 AND NOT EXISTS (SELECT 1 FROM hidden_suggestions h WHERE h.mbid = s.mbid)
         GROUP BY s.mbid ORDER BY min(s.position), min(s.name)",
    )
    .bind(id)
    .fetch_all(&s.db)
    .await?;
    // An older answer, or another source's, is better than an error.
    render(SimilarList { id, failed: failed && artists.is_empty(), artists })
}

/// Asks the sources that have not answered for this artist in the last 7 days; true if one failed.
async fn ask_now(db: &PgPool, artist: i64, mbid: &Uuid) -> anyhow::Result<bool> {
    let recent: Vec<String> = sqlx::query_scalar("SELECT source FROM similar_fetches WHERE artist_id = $1 AND fetched_at >= now() - interval '7 days'")
        .bind(artist)
        .fetch_all(db)
        .await?;
    let mut failed = false;
    for (source, label) in SOURCES.iter().filter(|s| !recent.iter().any(|r| r == s.0)) {
        match similar::fetch(source, db, mbid).await {
            Ok(found) => store(db, artist, source, &found).await?,
            Err(e) => {
                tracing::warn!("Similar artists from {label}: {e:#}");
                failed = true;
            }
        }
    }
    Ok(failed)
}

#[derive(sqlx::FromRow)]
struct SongRow {
    title: String,
    /// The album in the library, or the source's title when there is none like it.
    album: String,
    album_id: Option<i64>,
    /// For its cover.
    album_mbid: Option<String>,
    /// "1991 · Album + Live"
    about: String,
    monitored: bool,
}

#[derive(Template)]
#[template(path = "artist_top_songs.html")]
struct TopSongs {
    id: i64,
    songs: Vec<SongRow>,
    failed: bool,
}

/// The artist's top songs from the first source that has some, each with the album to monitor for it.
async fn top_songs(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let Some(mbid) = askable(&s.db, id).await? else { return Ok(NOT_ASKABLE.into_response()) };
    let mut failed = false;
    for (source, label) in SOURCES {
        match similar::top_songs(source, &s.db, &mbid).await {
            Ok(songs) if songs.is_empty() => {}
            Ok(songs) => return render(TopSongs { id, songs: match_albums(&s.db, id, &songs).await?, failed: false }),
            Err(e) => {
                tracing::warn!("Top songs from {label}: {e:#}");
                failed = true;
            }
        }
    }
    render(TopSongs { id, songs: Vec::new(), failed })
}

/// Finds each song's album among the artist's by title, as it is or without an ending like "(Remastered)" or
/// "- Deluxe". Of several, a studio album wins over singles and compilations, then the oldest.
async fn match_albums(db: &PgPool, artist: i64, songs: &[Song]) -> Result<Vec<SongRow>, sqlx::Error> {
    sqlx::query_as(
        r"SELECT s.title, coalesce(r.title, s.album) AS album, r.id AS album_id, r.mbid::text AS album_mbid, coalesce(r.monitored, false) AS monitored,
                 concat_ws(' · ', nullif(left(r.first_release_date, 4), ''), nullif(array_to_string(r.primary_type || r.secondary_types, ' + '), '')) AS about
          FROM unnest($2::text[], $3::text[]) WITH ORDINALITY s(title, album, n)
          LEFT JOIN LATERAL (
              SELECT * FROM release_groups g
              WHERE g.artist_id = $1 AND norm_name(g.title) <> ''
                AND norm_name(g.title) IN (norm_name(s.album), norm_name(regexp_replace(s.album, '\s*[(\[].*$|\s+-\s.*$', '')))
              ORDER BY norm_name(g.title) = norm_name(s.album) DESC, g.primary_type = 'Album' DESC, cardinality(g.secondary_types),
                       nullif(g.first_release_date, '') NULLS LAST, g.id
              LIMIT 1) r ON true
          ORDER BY s.n",
    )
    .bind(artist)
    .bind(songs.iter().map(|s| s.title.as_str()).collect::<Vec<_>>())
    .bind(songs.iter().map(|s| s.album.as_str()).collect::<Vec<_>>())
    .fetch_all(db)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn artist(db: &PgPool, name: &str, monitor: bool, custom: bool) -> (i64, Uuid) {
        let mbid = Uuid::new_v4();
        let q = "INSERT INTO artists (mbid, name, sort_name, monitor_new, custom) VALUES ($1, $2, $2, $3, $4) RETURNING id";
        (sqlx::query_scalar(q).bind(mbid).bind(name).bind(monitor).bind(custom).fetch_one(db).await.unwrap(), mbid)
    }

    fn similar(name: &str, n: u128) -> Similar {
        Similar { mbid: Uuid::from_u128(n), name: name.into() }
    }

    async fn names(db: &PgPool, hidden: bool) -> Vec<String> {
        suggestions(db, hidden).await.unwrap().into_iter().map(|s| s.name).collect()
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn ranks_by_how_many_artists_point_to_one(db: PgPool) {
        let (a, a_mbid) = artist(&db, "A", true, false).await;
        let (b, _) = artist(&db, "B", true, false).await;
        let (off, _) = artist(&db, "Off", false, false).await;
        // Another source repeating one artist's answer is no second artist.
        store(&db, a, "one", &[similar("Close", 1), similar("Both", 2), similar("Close again", 1)]).await.unwrap();
        store(&db, a, "two", &[similar("Close", 1)]).await.unwrap();
        store(&db, b, "one", &[Similar { mbid: a_mbid, name: "A".into() }, similar("Far", 3), similar("Both", 2)]).await.unwrap();
        store(&db, off, "one", &[similar("Not monitored", 4)]).await.unwrap();
        assert_eq!(names(&db, false).await, ["Both", "Close", "Far"]);
        assert_eq!(suggestions(&db, false).await.unwrap()[0].because_names, ["A", "B"]);

        sqlx::query("INSERT INTO hidden_suggestions VALUES ($1)").bind(Uuid::from_u128(1)).execute(&db).await.unwrap();
        assert_eq!((names(&db, false).await, names(&db, true).await), (vec!["Both".into(), "Far".into()], vec!["Close".to_string()]));

        // A new answer replaces only that source's old one.
        store(&db, a, "one", &[]).await.unwrap();
        assert_eq!(names(&db, false).await, ["Far", "Both"]);
        assert_eq!(names(&db, true).await, ["Close"]);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn lists_artists_similar_to_one(db: PgPool) {
        let (a, _) = artist(&db, "A", false, false).await;
        let (b, b_mbid) = artist(&db, "B", false, false).await;
        // Every source has answered, so none is asked.
        for (source, _) in SOURCES {
            store(&db, a, source, &[similar("New", 1), Similar { mbid: b_mbid, name: "B".into() }, similar("Unwanted", 2)]).await.unwrap();
        }
        sqlx::query("INSERT INTO hidden_suggestions VALUES ($1)").bind(Uuid::from_u128(2)).execute(&db).await.unwrap();
        let open = async || similar_to(User { username: "u".into() }, State(AppState { db: db.clone() }), Path(a)).await.ok().unwrap();
        assert_eq!(open().await.status(), StatusCode::NOT_FOUND);
        crate::library::set_setting(&db, ENABLED, "on").await.unwrap();
        let page = String::from_utf8(axum::body::to_bytes(open().await.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
        assert!(page.contains(r#"aria-label="Add New""#) && page.contains(&format!(r#"href="/artists/{b}""#)), "{page}");
        assert!(!page.contains(r#"aria-label="Add B""#) && !page.contains("Unwanted"), "{page}");
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn finds_the_album_of_a_top_song(db: PgPool) {
        let (a, _) = artist(&db, "A", true, false).await;
        let (other, _) = artist(&db, "B", true, false).await;
        for (artist, title, kind, secondary, date) in [
            (a, "Nevermind", "Single", "{}", "1990"),
            (a, "Nevermind", "Album", "{Compilation}", "1989"),
            (a, "Nevermind", "Album", "{}", "1991-09-24"),
            (a, "Live (Deluxe)", "Album", "{}", "2000"),
            (a, "Live", "Album", "{Live}", "1999"),
            (other, "Elsewhere", "Album", "{}", "2001"),
        ] {
            let q = "INSERT INTO release_groups (mbid, artist_id, title, primary_type, secondary_types, first_release_date) VALUES ($1, $2, $3, $4, $5::text[], $6)";
            sqlx::query(q).bind(Uuid::new_v4()).bind(artist).bind(title).bind(kind).bind(secondary).bind(date).execute(&db).await.unwrap();
        }
        let song = |album: &str| Song { title: "S".into(), album: album.into() };
        let songs = ["NEVERMIND (Remastered)", "Nevermind - 30th Anniversary", "Live (Deluxe)", "Live [Remastered]", "Elsewhere", "(???)"].map(song);
        let found: Vec<(String, String)> = match_albums(&db, a, &songs).await.unwrap().into_iter().map(|r| (r.album, r.about)).collect();
        let expected = [
            ("Nevermind", "1991 · Album"),
            ("Nevermind", "1991 · Album"),
            ("Live (Deluxe)", "2000 · Album"),
            ("Live", "1999 · Album + Live"),
            ("Elsewhere", ""),
            ("(???)", ""),
        ];
        assert_eq!(found, expected.map(|(a, b)| (a.to_string(), b.to_string())));
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn off_until_turned_on(db: PgPool) {
        artist(&db, "A", true, false).await;
        assert!(!enabled(&db).await.unwrap());
        // A lookup would leave a row, or fail and return true.
        assert!(!fetch_due(&db).await.unwrap());
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM similar_fetches").fetch_one(&db).await.unwrap(), 0);
        crate::library::set_setting(&db, ENABLED, "on").await.unwrap();
        assert!(enabled(&db).await.unwrap());
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn asks_about_monitored_artists_once_a_week(db: PgPool) {
        let (a, mbid) = artist(&db, "A", true, false).await;
        artist(&db, "Off", false, false).await;
        artist(&db, "Custom", true, true).await;
        assert_eq!(due(&db, "one").await.unwrap(), [(a, mbid)]);
        store(&db, a, "one", &[]).await.unwrap();
        assert!(due(&db, "one").await.unwrap().is_empty());
        assert_eq!(due(&db, "two").await.unwrap(), [(a, mbid)]);
        sqlx::query("UPDATE similar_fetches SET fetched_at = now() - interval '8 days'").execute(&db).await.unwrap();
        assert_eq!(due(&db, "one").await.unwrap(), [(a, mbid)]);
        // Removed during the lookup.
        store(&db, a + 100, "one", &[similar("X", 1)]).await.unwrap();
    }
}
