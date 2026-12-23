//! Albums, tracks, files and images in Lidarr's format.
use std::collections::HashMap;

use super::*;
use crate::{
    library::{self, TrackFile},
    metadata::musicbrainz::Track,
    sources::torznab::Quality,
};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/album", get(list))
        .route("/album/{id}", get(one))
        .route("/track", get(tracks))
        .route("/track/{id}", get(track))
        .route("/trackfile", get(files))
        .route("/trackfile/{id}", get(file))
        .route("/mediacover/artist/{id}/{file}", get(photo))
        .route("/mediacover/album/{id}/{file}", get(cover))
}

/// Each album's files, their size and its tracks. An album whose tracklist isn't known has at least one track, so it never
/// looks complete; `tracks` leaves out unmonitored albums without files, as Lidarr does.
macro_rules! counts {
    () => {
        "SELECT x.*, CASE WHEN x.monitored OR x.files > 0 THEN x.all_tracks ELSE 0 END AS tracks FROM (
            SELECT r.id, r.artist_id, r.monitored, f.files, f.size, greatest(f.files, (SELECT count(*) FROM tracks t WHERE t.release_group_id = r.id), 1) AS all_tracks
            FROM release_groups r CROSS JOIN LATERAL
                 (SELECT count(*) AS files, coalesce(sum(size), 0)::bigint AS size FROM files WHERE release_group_id = r.id) f) x"
    };
}
pub(super) use counts;

pub(super) enum Which<'a> {
    All,
    Artist(i64),
    Ids(&'a [i64]),
    Mbid(uuid::Uuid),
}

#[derive(sqlx::FromRow)]
struct Row {
    id: i64,
    mbid: String,
    artist_id: i64,
    title: String,
    primary_type: String,
    secondary_types: Vec<String>,
    first_release_date: String,
    monitored: bool,
    last_search_at: Option<DateTime<Utc>>,
    files: i64,
    size: i64,
    tracks: i64,
    all_tracks: i64,
    duration: i64,
    /// Disc numbers and their formats.
    discs: Vec<i32>,
    formats: Vec<String>,
}

/// Albums as Lidarr shows them, each with its artist, oldest first.
pub(super) async fn resources(db: &PgPool, fixed: &Fixed, which: Which<'_>) -> sqlx::Result<Vec<Value>> {
    let (artist, ids, mbid) = match which {
        Which::All => (None, None, None),
        Which::Artist(a) => (Some(a), None, None),
        Which::Ids(ids) => (None, Some(ids), None),
        Which::Mbid(m) => (None, None, Some(m)),
    };
    let rows: Vec<Row> = sqlx::query_as(concat!(
        "SELECT r.id, r.mbid::text AS mbid, r.artist_id, r.title, r.primary_type, r.secondary_types, r.first_release_date, r.monitored, r.last_search_at,
                c.files, c.size, c.tracks, c.all_tracks,
                (SELECT coalesce(sum(length_ms), 0)::bigint FROM tracks t WHERE t.release_group_id = r.id) AS duration,
                ARRAY(SELECT disc FROM tracks t WHERE t.release_group_id = r.id GROUP BY disc ORDER BY disc) AS discs,
                ARRAY(SELECT coalesce(max(format), '') FROM tracks t WHERE t.release_group_id = r.id GROUP BY disc ORDER BY disc) AS formats
         FROM release_groups r JOIN (",
        counts!(),
        ") c ON c.id = r.id
         WHERE ($1::bigint IS NULL OR r.artist_id = $1) AND ($2::bigint[] IS NULL OR r.id = ANY($2)) AND ($3::uuid IS NULL OR r.mbid = $3)
         ORDER BY r.first_release_date, r.id"
    ))
    .bind(artist)
    .bind(ids)
    .bind(mbid)
    .fetch_all(db)
    .await?;
    let mut owners: Vec<i64> = rows.iter().map(|r| r.artist_id).collect();
    owners.sort_unstable();
    owners.dedup();
    let artists: HashMap<i64, Value> =
        super::artists::resources(db, fixed, Some(&owners)).await?.into_iter().filter_map(|a| Some((a["id"].as_i64()?, a))).collect();
    Ok(rows.into_iter().map(|r| resource(r, fixed, &artists)).collect())
}

fn resource(r: Row, fixed: &Fixed, artists: &HashMap<i64, Value>) -> Value {
    let media: Vec<Value> =
        r.discs.iter().zip(&r.formats).map(|(n, f)| json!({ "mediumNumber": n, "mediumName": "", "mediumFormat": f })).collect();
    let mut v = json!({
        "id": r.id, "title": r.title, "disambiguation": "", "overview": "", "artistId": r.artist_id, "foreignAlbumId": r.mbid,
        "monitored": r.monitored, "anyReleaseOk": true, "profileId": fixed.quality, "duration": r.duration, "albumType": r.primary_type,
        "secondaryTypes": r.secondary_types, "mediumCount": media.len(), "media": media, "ratings": { "votes": 0, "value": 0 },
        "genres": [], "links": [],
        "images": [cover_image(r.id, &r.mbid)],
        "artist": artists.get(&r.artist_id),
        // Zuppa keeps one tracklist per album, not its editions.
        "releases": [{
            "id": r.id, "albumId": r.id, "foreignReleaseId": r.mbid, "title": r.title, "status": "Official", "duration": r.duration,
            "trackCount": r.all_tracks, "media": media, "mediumCount": media.len(), "disambiguation": "", "country": [], "label": [],
            "format": r.formats.first().cloned().unwrap_or_default(), "monitored": true,
        }],
        "statistics": {
            "trackFileCount": r.files, "trackCount": r.tracks, "totalTrackCount": r.all_tracks, "sizeOnDisk": r.size,
            "percentOfTracks": super::artists::percent(r.files, r.tracks),
        },
    });
    if let Some(d) = date(&r.first_release_date) {
        v["releaseDate"] = json!(d);
    }
    if let Some(t) = r.last_search_at {
        v["lastSearchTime"] = json!(time(t));
    }
    v
}

fn cover_image(id: i64, mbid: &str) -> Value {
    json!({ "url": format!("/api/v1/mediacover/album/{id}/cover.jpg"), "coverType": "cover", "extension": ".jpg", "remoteUrl": cover_url(mbid) })
}

pub(super) fn cover_url(mbid: &str) -> String {
    format!("https://coverartarchive.org/release-group/{mbid}/front-500")
}

/// A MusicBrainz date ("2019", "2019-05", "2019-05-02") as Lidarr writes it, from the first day it can mean.
pub(super) fn date(s: &str) -> Option<String> {
    let full = match s.len() {
        4 => format!("{s}-01-01"),
        7 => format!("{s}-01"),
        _ => s.to_owned(),
    };
    chrono::NaiveDate::parse_from_str(&full, "%Y-%m-%d").ok().map(|d| format!("{d}T00:00:00Z"))
}

/// A format by id and name, as Lidarr's quality.
pub(super) fn quality(format: Option<&crate::sources::torznab::Format>) -> Value {
    let (id, name) = format.map_or((0, "Unknown"), |f| (f.id, f.name.as_str()));
    json!({ "quality": { "id": id, "name": name }, "revision": { "version": 1, "real": 0, "isRepack": false } })
}

async fn list(State(s): State<AppState>, q: Q) -> Answer {
    let ids = q.ids("albumIds")?;
    let which = if !ids.is_empty() {
        Which::Ids(&ids)
    } else if let Some(m) = q.text("foreignAlbumId") {
        let Ok(m) = m.parse() else { return Ok(Json(json!([])).into_response()) };
        Which::Mbid(m)
    } else if let Some(a) = q.id("artistId")? {
        Which::Artist(a)
    } else {
        Which::All
    };
    Ok(Json(resources(&s.db, &Fixed::load(&s.db).await?, which).await?).into_response())
}

async fn one(State(s): State<AppState>, Path(id): Path<i64>) -> Answer {
    let found = resources(&s.db, &Fixed::load(&s.db).await?, Which::Ids(&[id])).await?;
    Ok(found.into_iter().next().map_or_else(missing, |a| Json(a).into_response()))
}

// ---- Tracks ----

#[derive(sqlx::FromRow)]
struct TrackRow {
    id: i64,
    release_group_id: i64,
    artist_id: i64,
    disc: i32,
    position: i32,
    title: String,
    recording_id: String,
    length_ms: Option<i32>,
}

/// The stored tracks of these albums, each with the file it has.
async fn track_resources(db: &PgPool, albums: &[i64]) -> sqlx::Result<Vec<Value>> {
    let rows: Vec<TrackRow> = sqlx::query_as(
        "SELECT t.id, t.release_group_id, r.artist_id, t.disc, t.position, t.title, t.recording_id, t.length_ms
         FROM tracks t JOIN release_groups r ON r.id = t.release_group_id WHERE r.id = ANY($1) ORDER BY r.first_release_date, r.id, t.disc, t.position",
    )
    .bind(albums)
    .fetch_all(db)
    .await?;
    let files: Vec<TrackFile> = sqlx::query_as(
        "SELECT id, release_group_id, disc, track, title, format, path, mb_recording_id, duration FROM files WHERE release_group_id = ANY($1)
         ORDER BY disc NULLS LAST, track NULLS LAST, path",
    )
    .bind(albums)
    .fetch_all(db)
    .await?;
    let mut by_album: HashMap<i64, Vec<TrackFile>> = HashMap::new();
    for f in files {
        by_album.entry(f.release_group_id.unwrap_or_default()).or_default().push(f);
    }
    let mut out = Vec::new();
    for album in rows.chunk_by(|a, b| a.release_group_id == b.release_group_id) {
        let list = album
            .iter()
            .map(|t| Track { disc: t.disc, position: t.position, title: t.title.clone(), recording_id: t.recording_id.clone(), length_ms: t.length_ms, format: None })
            .collect();
        // Tracks come back in the same order; files without a track follow them and have no place here.
        let merged = library::merge_tracks(list, by_album.remove(&album[0].release_group_id).unwrap_or_default());
        for (i, (t, m)) in album.iter().zip(merged).enumerate() {
            let file = m.file.map_or(0, |f| f.2);
            let ms = t.length_ms.unwrap_or_else(|| m.duration.unwrap_or(0) * 1000);
            out.push(json!({
                "id": t.id, "artistId": t.artist_id, "albumId": t.release_group_id, "foreignTrackId": t.recording_id, "foreignRecordingId": t.recording_id,
                "trackFileId": file, "hasFile": file != 0, "explicit": false, "absoluteTrackNumber": i + 1, "trackNumber": t.position.to_string(),
                "mediumNumber": t.disc, "title": t.title, "duration": ms, "ratings": { "votes": 0, "value": 0 },
            }));
        }
    }
    Ok(out)
}

async fn tracks(State(s): State<AppState>, q: Q) -> Answer {
    let ids = q.ids("trackIds")?;
    // Zuppa's one edition of an album has the album's id.
    let album = q.id("albumId")?.or(q.id("albumReleaseId")?);
    let albums: Vec<i64> = if let Some(album) = album {
        let Some(mbid): Option<String> = sqlx::query_scalar("SELECT mbid::text FROM release_groups WHERE id = $1").bind(album).fetch_optional(&s.db).await? else {
            return Ok(Json(json!([])).into_response());
        };
        // Fetches the tracklist if needed, like the album's page. Not done for a whole artist: that could be hundreds of lookups.
        if let Err(e) = library::cached_tracklist(&s.db, album, &mbid).await {
            tracing::warn!("tracklist for {mbid}: {e:#}");
        }
        vec![album]
    } else if !ids.is_empty() {
        sqlx::query_scalar("SELECT DISTINCT release_group_id FROM tracks WHERE id = ANY($1)").bind(&ids).fetch_all(&s.db).await?
    } else if let Some(artist) = q.id("artistId")? {
        sqlx::query_scalar("SELECT id FROM release_groups WHERE artist_id = $1").bind(artist).fetch_all(&s.db).await?
    } else {
        return Ok(bad("artistId", "artistId, albumId or trackIds is required"));
    };
    let mut found = track_resources(&s.db, &albums).await?;
    if !ids.is_empty() {
        found.retain(|t| t["id"].as_i64().is_some_and(|id| ids.contains(&id)));
    }
    Ok(Json(found).into_response())
}

async fn track(State(s): State<AppState>, Path(id): Path<i64>) -> Answer {
    let album: Option<i64> = sqlx::query_scalar("SELECT release_group_id FROM tracks WHERE id = $1").bind(id).fetch_optional(&s.db).await?;
    let found = track_resources(&s.db, album.as_slice()).await?;
    Ok(found.into_iter().find(|t| t["id"] == id).map_or_else(missing, |t| Json(t).into_response()))
}

// ---- Files ----

#[derive(sqlx::FromRow)]
struct FileRow {
    id: i64,
    album_id: Option<i64>,
    artist_id: Option<i64>,
    path: String,
    size: i64,
    format: String,
    bitrate: Option<i32>,
    bit_depth: Option<i32>,
}

/// Files of an artist, of albums, or by id; with none of them, the ones without an album.
async fn file_resources(db: &PgPool, artist: Option<i64>, albums: &[i64], ids: &[i64]) -> sqlx::Result<Vec<Value>> {
    let q: Quality = crate::settings::active_quality(db).await?;
    let rows: Vec<FileRow> = sqlx::query_as(
        "SELECT f.id, r.id AS album_id, r.artist_id, f.path, f.size, f.format, f.bitrate, f.bit_depth
         FROM files f LEFT JOIN release_groups r ON r.id = f.release_group_id
         WHERE CASE WHEN $1::bigint IS NOT NULL THEN r.artist_id = $1 WHEN $2 <> '{}'::bigint[] THEN r.id = ANY($2)
                    WHEN $3 <> '{}'::bigint[] THEN f.id = ANY($3) ELSE r.id IS NULL END
         ORDER BY f.path",
    )
    .bind(artist)
    .bind(albums)
    .bind(ids)
    .fetch_all(db)
    .await?;
    let cutoff = q.upgrade_until.and_then(|u| q.formats.iter().find(|f| f.id == u)).map(|f| q.rank(f));
    Ok(rows
        .into_iter()
        .map(|f| {
            let format = q.file_format(&f.format, f.bitrate, f.bit_depth);
            let below = cutoff.zip(format).is_some_and(|(c, f)| q.rank(f) > c);
            json!({
                "id": f.id, "artistId": f.artist_id.unwrap_or(0), "albumId": f.album_id.unwrap_or(0), "path": f.path, "size": f.size,
                "quality": quality(format), "qualityCutoffNotMet": below, "customFormats": [],
            })
        })
        .collect())
}

async fn files(State(s): State<AppState>, q: Q) -> Answer {
    let (artist, albums, ids) = (q.id("artistId")?, q.ids("albumId")?, q.ids("trackFileIds")?);
    if artist.is_none() && albums.is_empty() && ids.is_empty() && !q.flag("unmapped", false)? {
        return Ok(bad("artistId", "artistId, albumId, trackFileIds or unmapped is required"));
    }
    Ok(Json(file_resources(&s.db, artist, &albums, &ids).await?).into_response())
}

async fn file(State(s): State<AppState>, Path(id): Path<i64>) -> Answer {
    Ok(file_resources(&s.db, None, &[], &[id]).await?.into_iter().next().map_or_else(missing, |f| Json(f).into_response()))
}

// ---- Images ----

async fn image(db: &PgPool, headers: &axum::http::HeaderMap, album: bool, id: i64) -> Answer {
    let sql = if album { "SELECT mbid FROM release_groups WHERE id = $1" } else { "SELECT mbid FROM artists WHERE id = $1" };
    let Some(mbid): Option<uuid::Uuid> = sqlx::query_scalar(sql).bind(id).fetch_optional(db).await? else { return Ok(missing()) };
    let db = db.clone();
    let data = library::detached(async move { if album { library::load_cover(&db, &mbid).await } else { library::load_photo(&db, &mbid).await } }).await?;
    if data.is_none() {
        return Ok(missing());
    }
    library::cached_image(headers, data).map_err(|e| Fail(e.into_response()))
}

async fn photo(State(s): State<AppState>, headers: axum::http::HeaderMap, Path((id, _)): Path<(i64, String)>) -> Answer {
    image(&s.db, &headers, false, id).await
}

async fn cover(State(s): State<AppState>, headers: axum::http::HeaderMap, Path((id, _)): Path<(i64, String)>) -> Answer {
    image(&s.db, &headers, true, id).await
}

#[cfg(test)]
mod tests {
    use super::{super::tests::*, *};

    #[test]
    fn dates() {
        assert_eq!(date("2019").as_deref(), Some("2019-01-01T00:00:00Z"));
        assert_eq!(date("2019-05").as_deref(), Some("2019-05-01T00:00:00Z"));
        assert_eq!(date("2019-05-02").as_deref(), Some("2019-05-02T00:00:00Z"));
        assert_eq!((date(""), date("bogus")), (None, None));
    }

    /// Two tracks, the second one with a file.
    async fn with_file(db: &PgPool, album: i64) -> i64 {
        for n in [1, 2] {
            sqlx::query("INSERT INTO tracks (release_group_id, disc, position, title, recording_id, length_ms) VALUES ($1, 1, $2, 'T', $2::text, 1000)")
                .bind(album).bind(n).execute(db).await.unwrap();
        }
        sqlx::query_scalar("INSERT INTO files (path, size, format, release_group_id, disc, track, bitrate) VALUES ('/music/a.mp3', 5, 'mp3', $1, 1, 2, 320) RETURNING id")
            .bind(album).fetch_one(db).await.unwrap()
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn library_matches_lidarr(db: PgPool) {
        let api = Api::new(&db).await;
        let (artist, id) = album(&db, "A", "2019").await;
        let file = with_file(&db, id).await;
        let undated = album_of(&db, artist, "Undated", "").await;
        sqlx::query("UPDATE release_groups SET monitored = false WHERE id = $1").bind(undated).execute(&db).await.unwrap();

        let a = api.valid("artist", "ArtistResource").await[0].clone();
        assert_eq!((&a["monitored"], &a["monitorNewItems"]), (&json!(true), &json!("none")));
        assert_eq!(a["statistics"], json!({ "albumCount": 2, "trackFileCount": 1, "trackCount": 2, "totalTrackCount": 3, "sizeOnDisk": 5, "percentOfTracks": 50.0 }));

        let albums = api.valid(&format!("album?artistId={artist}"), "AlbumResource").await;
        assert_eq!(albums.as_array().unwrap().len(), 2);
        let one = api.valid(&format!("album/{id}"), "AlbumResource").await;
        assert_eq!((&one["releaseDate"], &one["statistics"]["percentOfTracks"], &one["artist"]["id"]), (&json!("2019-01-01T00:00:00Z"), &json!(50.0), &json!(artist)));
        assert_eq!(api.get(&format!("album?foreignAlbumId={}", one["foreignAlbumId"].as_str().unwrap())).await, json!([one]));
        assert_eq!(api.get(&format!("album?albumIds={id}&albumIds={undated}")).await.as_array().unwrap().len(), 2);
        assert_eq!(api.call("GET", "album?artistId=x", Value::Null).await.0, 400);

        let tracks = api.valid(&format!("track?albumId={id}"), "TrackResource").await;
        assert_eq!((&tracks[0]["hasFile"], &tracks[0]["trackFileId"]), (&json!(false), &json!(0)));
        assert_eq!((&tracks[1]["hasFile"], &tracks[1]["trackFileId"]), (&json!(true), &json!(file)));
        assert_eq!(api.get(&format!("track?artistId={artist}")).await, tracks);
        assert_eq!(api.get(&format!("track/{}", tracks[1]["id"])).await, tracks[1]);
        assert_eq!(api.call("GET", "track", Value::Null).await.0, 400);

        let files = api.valid(&format!("trackfile?albumId={id}"), "TrackFileResource").await;
        assert_eq!(files[0]["quality"]["quality"]["name"], "MP3 320");
        assert_eq!(api.get(&format!("trackfile/{file}")).await, files[0]);
        assert_eq!(api.call("GET", "trackfile", Value::Null).await.0, 400);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn images_come_from_the_cache(db: PgPool) {
        let api = Api::new(&db).await;
        let (artist, id) = album(&db, "A", "2019").await;
        sqlx::query("INSERT INTO images (key, data) SELECT 'cover:' || mbid, $2 FROM release_groups WHERE id = $1")
            .bind(id).bind(&b"\xFF\xD8\xFFx"[..]).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO images (key) SELECT 'artist:' || mbid FROM artists WHERE id = $1").bind(artist).execute(&db).await.unwrap();
        let url = api.get(&format!("album/{id}")).await["images"][0]["url"].as_str().unwrap().replace("/api/v1/", "");
        assert_eq!(api.call("GET", &url, Value::Null).await.0, 200);
        assert_eq!(api.call("GET", &format!("MediaCover/artist/{artist}/poster.jpg"), Value::Null).await.0, 404);
        assert_eq!(api.call("GET", "mediacover/album/999/cover.jpg", Value::Null).await.0, 404);
    }
}
