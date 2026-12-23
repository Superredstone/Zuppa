//! Artists in Lidarr's format.
use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/artist", get(list)).route("/artist/{id}", get(one))
}

#[derive(sqlx::FromRow)]
struct Row {
    id: i64,
    mbid: String,
    name: String,
    sort_name: String,
    disambiguation: String,
    added_at: DateTime<Utc>,
    monitor_new: bool,
    tags: Vec<i64>,
    monitored: bool,
    albums: i64,
    files: i64,
    size: i64,
    tracks: i64,
    all_tracks: i64,
}

/// Artists as Lidarr shows them; all of them without `ids`.
pub(super) async fn resources(db: &PgPool, fixed: &Fixed, ids: Option<&[i64]>) -> sqlx::Result<Vec<Value>> {
    let rows: Vec<Row> = sqlx::query_as(concat!(
        "SELECT a.id, a.mbid::text AS mbid, a.name, a.sort_name, a.disambiguation, a.added_at, a.monitor_new,
                ARRAY(SELECT tag_id FROM artist_tags t WHERE t.artist_id = a.id ORDER BY tag_id) AS tags,
                coalesce(bool_or(c.monitored), false) AS monitored, count(c.id) AS albums, coalesce(sum(c.files), 0)::bigint AS files,
                coalesce(sum(c.size), 0)::bigint AS size, coalesce(sum(c.tracks), 0)::bigint AS tracks, coalesce(sum(c.all_tracks), 0)::bigint AS all_tracks
         FROM artists a LEFT JOIN (",
        super::albums::counts!(),
        ") c ON c.artist_id = a.id WHERE $1::bigint[] IS NULL OR a.id = ANY($1) GROUP BY a.id ORDER BY a.sort_name, a.id"
    ))
    .bind(ids)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(|r| resource(r, fixed)).collect())
}

fn resource(r: Row, fixed: &Fixed) -> Value {
    json!({
        "id": r.id, "artistName": r.name, "sortName": r.sort_name, "cleanName": clean(&r.name), "disambiguation": r.disambiguation,
        "foreignArtistId": r.mbid, "mbId": r.mbid, "status": "continuing", "ended": false, "artistType": "", "overview": "",
        "links": [], "genres": [], "ratings": { "votes": 0, "value": 0 },
        "images": [{ "url": format!("/api/v1/mediacover/artist/{}/poster.jpg", r.id), "coverType": "poster", "extension": ".jpg" }],
        "path": fixed.artist_path(&r.name), "rootFolderPath": fixed.root, "qualityProfileId": fixed.quality, "metadataProfileId": ONLY,
        "monitored": r.monitor_new || r.monitored, "monitorNewItems": if r.monitor_new { "all" } else { "none" },
        "tags": r.tags, "added": time(r.added_at),
        "statistics": {
            "albumCount": r.albums, "trackFileCount": r.files, "trackCount": r.tracks, "totalTrackCount": r.all_tracks, "sizeOnDisk": r.size,
            "percentOfTracks": percent(r.files, r.tracks),
        },
    })
}

pub(super) fn clean(name: &str) -> String {
    name.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase()
}

pub(super) fn percent(files: i64, tracks: i64) -> f64 {
    if tracks == 0 { 0.0 } else { 100.0 * files as f64 / tracks as f64 }
}

async fn list(State(s): State<AppState>, q: Q) -> Answer {
    let mut all = resources(&s.db, &Fixed::load(&s.db).await?, None).await?;
    if let Some(mbid) = q.text("mbId") {
        all.retain(|a| a["mbId"].as_str().is_some_and(|m| m.eq_ignore_ascii_case(mbid)));
    }
    Ok(Json(all).into_response())
}

async fn one(State(s): State<AppState>, Path(id): Path<i64>) -> Answer {
    let found = resources(&s.db, &Fixed::load(&s.db).await?, Some(&[id])).await?;
    Ok(found.into_iter().next().map_or_else(missing, |a| Json(a).into_response()))
}

#[cfg(test)]
mod tests {
    use super::{super::tests::*, *};

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn artist_without_albums_is_valid(db: PgPool) {
        let api = Api::new(&db).await;
        album(&db, "AC/DC", "").await;
        sqlx::query("DELETE FROM release_groups").execute(&db).await.unwrap();
        let a = api.valid("artist", "ArtistResource").await[0].clone();
        assert_eq!((&a["monitored"], &a["path"]), (&json!(false), &json!("/music/AC+DC")));
        assert_eq!(a["statistics"], json!({ "albumCount": 0, "trackFileCount": 0, "trackCount": 0, "totalTrackCount": 0, "sizeOnDisk": 0, "percentOfTracks": 0.0 }));
        assert_eq!(api.get(&format!("artist?mbId={}", a["mbId"].as_str().unwrap())).await, json!([a]));
        assert_eq!(api.get("artist?mbId=other").await, json!([]));
        assert_eq!(api.call("GET", "artist/999", Value::Null).await.0, 404);
    }
}
