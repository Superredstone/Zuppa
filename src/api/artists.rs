//! Artists in Lidarr's format.
use super::*;
use crate::{
    library,
    metadata::{self, musicbrainz::Artist},
};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/artist", get(list).post(add))
        .route("/artist/{id}", get(one).put(update).delete(remove))
        .route("/artist/lookup", get(lookup))
        .route("/artist/editor", axum::routing::put(editor))
}

#[derive(sqlx::FromRow, Default)]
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

// ---- Lookup ----

/// The MusicBrainz ID in a search term: `lidarr:<id>`, `lidarrid:<id>`, `mbid:<id>` or the ID alone.
pub(super) fn mbid_term(term: &str) -> Option<uuid::Uuid> {
    let lower = term.trim().to_ascii_lowercase();
    ["lidarr:", "lidarrid:", "mbid:"].iter().find_map(|p| lower.strip_prefix(p)).unwrap_or(&lower).trim().parse().ok()
}

pub(super) fn term(q: &Q) -> Result<&str, Fail> {
    q.text("term").map(str::trim).filter(|t| !t.is_empty()).ok_or_else(|| Fail(bad("term", "term is required")))
}

/// Whether the metadata source answered that it has no such item.
pub(super) fn not_found(e: &anyhow::Error) -> bool {
    e.chain().filter_map(|c| c.downcast_ref::<reqwest::Error>()).any(|r| r.status() == Some(reqwest::StatusCode::NOT_FOUND))
}

/// An artist of the metadata source that isn't in Zuppa.
pub(super) fn found(a: &Artist, fixed: &Fixed) -> Value {
    let row = Row { mbid: a.id.clone(), name: a.name.clone(), sort_name: a.sort_name.clone(), disambiguation: a.disambiguation.clone(), ..Default::default() };
    let mut v = resource(row, fixed);
    v["monitorNewItems"] = json!("all");
    v["images"] = a.image.iter().map(|url| json!({ "url": url, "remoteUrl": url, "coverType": "poster", "extension": ".jpg" })).collect();
    v["remotePoster"] = json!(a.image);
    v
}

/// Artists of Zuppa by their MusicBrainz ID.
pub(super) async fn known(db: &PgPool, fixed: &Fixed, mbids: &[&str]) -> sqlx::Result<std::collections::HashMap<String, Value>> {
    let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM artists WHERE mbid::text = ANY($1)").bind(mbids).fetch_all(db).await?;
    Ok(resources(db, fixed, Some(&ids)).await?.into_iter().filter_map(|a| Some((a["mbId"].as_str()?.to_owned(), a))).collect())
}

async fn lookup(State(s): State<AppState>, q: Q) -> Answer {
    let term = term(&q)?;
    let hits = match mbid_term(term) {
        Some(id) => match metadata::artist(&s.db, &id).await {
            Ok(a) => vec![a],
            Err(e) if not_found(&e) => vec![],
            Err(e) => return Err(e.into()),
        },
        None => metadata::search_artists(&s.db, term).await?,
    };
    let fixed = Fixed::load(&s.db).await?;
    let known = known(&s.db, &fixed, &hits.iter().map(|a| a.id.as_str()).collect::<Vec<_>>()).await?;
    Ok(Json(hits.iter().map(|a| known.get(&a.id).cloned().unwrap_or_else(|| found(a, &fixed))).collect::<Vec<_>>()).into_response())
}

// ---- Adding ----

/// Lidarr's monitoring options, in its order; they mean the same as `library::MONITOR_OPTIONS`.
const MONITOR: [&str; 7] = ["all", "future", "missing", "existing", "latest", "first", "none"];

/// What a new artist's request asks for, checked.
pub(super) struct Adding {
    mbid: uuid::Uuid,
    /// One of `library::MONITOR_OPTIONS`.
    option: String,
    monitor_new: bool,
    /// Monitor only these albums.
    only: Vec<uuid::Uuid>,
    search: bool,
}

impl Adding {
    /// `default` is the monitoring option for a request without one.
    pub(super) fn parse(body: &Value, default: &str) -> Result<Self, Fail> {
        let options = &body["addOptions"];
        let monitored = flag(body, "monitored")?.unwrap_or(true);
        let asked = choice(options, "monitor", &MONITOR)?.unwrap_or(default);
        let only = match &options["albumsToMonitor"] {
            Value::Null => vec![],
            v => serde_json::from_value(v.clone()).map_err(|_| Fail(bad("albumsToMonitor", "Must be a list of MusicBrainz release group IDs")))?,
        };
        Ok(Self {
            mbid: body["foreignArtistId"].as_str().and_then(|m| m.parse().ok()).unwrap_or_default(),
            option: if monitored && only.is_empty() { asked.into() } else { "none".into() },
            monitor_new: monitored && new_items(body)?.unwrap_or(true),
            only: if monitored { only } else { vec![] },
            search: flag(options, "searchForMissingAlbums")?.unwrap_or(false),
        })
    }
}

/// `monitorNewItems` as Zuppa's switch; Lidarr's "new" and "all" are the same here.
fn new_items(body: &Value) -> Result<Option<bool>, Fail> {
    Ok(choice(body, "monitorNewItems", &["all", "none", "new"])?.map(|c| c != "none"))
}

/// The tag ids of a body, all existing; None without a list.
async fn tag_ids(db: &PgPool, body: &Value) -> Result<Option<Vec<i64>>, Fail> {
    if body["tags"].is_null() {
        return Ok(None);
    }
    let mut ids = id_list(body, "tags")?;
    ids.sort_unstable();
    ids.dedup();
    let known: i64 = sqlx::query_scalar("SELECT count(*) FROM tags WHERE id = ANY($1)").bind(&ids).fetch_one(db).await?;
    if known != ids.len() as i64 {
        return Err(Fail(bad("tags", "No such tag")));
    }
    Ok(Some(ids))
}

/// Adds the artist a Lidarr body describes and starts the search it asks for; the id it gets.
pub(super) async fn insert(db: &PgPool, fixed: &Fixed, body: &Value, default: &str) -> Result<i64, Fail> {
    let adding = Adding::parse(body, default)?;
    if adding.mbid.is_nil() {
        return Err(Fail(bad("ForeignArtistId", "foreignArtistId must be a MusicBrainz artist ID")));
    }
    fixed.check(body)?;
    if let Some(path) = body["path"].as_str().filter(|p| !p.is_empty()) {
        let inside =
            std::path::Path::new(path).strip_prefix(&fixed.root).is_ok_and(|rest| rest.components().all(|c| matches!(c, std::path::Component::Normal(_))));
        if !inside {
            return Err(Fail(bad("Path", format!("Must be inside Zuppa's music folder: {}", fixed.root))));
        }
    }
    let tags = tag_ids(db, body).await?.unwrap_or_default();
    let there: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM artists WHERE mbid = $1)").bind(adding.mbid).fetch_one(db).await?;
    if there {
        return Err(Fail(bad("ForeignArtistId", "This artist has already been added.")));
    }
    let pool = db.clone();
    // Detached, so that a program hanging up can't stop it halfway.
    let id = library::detached(async move {
        let (id, _) = library::add_official_artist(&pool, adding.mbid, &adding.option, adding.monitor_new, None).await?;
        if !adding.only.is_empty() {
            sqlx::query("UPDATE release_groups SET monitored = true WHERE artist_id = $1 AND mbid = ANY($2)")
                .bind(id)
                .bind(&adding.only)
                .execute(&pool)
                .await?;
        }
        sqlx::query("INSERT INTO artist_tags SELECT $1, unnest($2::bigint[]) ON CONFLICT DO NOTHING").bind(id).bind(&tags).execute(&pool).await?;
        if adding.search {
            super::commands::search(pool.clone(), super::commands::missing_albums(&pool, id).await?);
        }
        Ok(id)
    })
    .await?;
    Ok(id)
}

async fn add(State(s): State<AppState>, Body(body): Body) -> Answer {
    let fixed = Fixed::load(&s.db).await?;
    let id = insert(&s.db, &fixed, &body, "all").await?;
    let added = resources(&s.db, &fixed, Some(&[id])).await?;
    Ok((StatusCode::CREATED, Json(added.into_iter().next())).into_response())
}

// ---- Editing and removing ----

/// What an edit does to one artist, worked out before anything is written.
struct Change {
    id: i64,
    monitor_new: bool,
    /// Unmonitor all its albums.
    off: bool,
}

/// Zuppa monitors albums: an artist reads as monitored while new albums or any of its albums are.
fn change(current: &Value, any_album: bool, body: &Value) -> Result<Change, Fail> {
    let monitored = flag(body, "monitored")?;
    let off = monitored == Some(false);
    let new = !off && new_items(body)?.unwrap_or(current["monitorNewItems"] == "all");
    if monitored == Some(true) && !new && !any_album {
        return Err(Fail(bad("monitored", "Nothing of this artist would be monitored. Monitor an album or new items instead")));
    }
    Ok(Change { id: current["id"].as_i64().unwrap_or_default(), monitor_new: new, off })
}

/// Checks the edit for every artist, then makes it. `apply` is Lidarr's applyTags.
async fn edit(db: &PgPool, fixed: &Fixed, ids: &[i64], body: &Value, apply: &str) -> Result<Vec<Value>, Fail> {
    fixed.check(body)?;
    let tags = tag_ids(db, body).await?;
    let current = resources(db, fixed, Some(ids)).await?;
    let any: Vec<i64> =
        sqlx::query_scalar("SELECT DISTINCT artist_id FROM release_groups WHERE monitored AND artist_id = ANY($1)").bind(ids).fetch_all(db).await?;
    let changes = current.iter().map(|a| change(a, any.iter().any(|id| a["id"] == *id), body)).collect::<Result<Vec<_>, _>>()?;
    let mut tx = db.begin().await?;
    for c in changes {
        sqlx::query("UPDATE artists SET monitor_new = $2 WHERE id = $1").bind(c.id).bind(c.monitor_new).execute(&mut *tx).await?;
        if c.off {
            sqlx::query("UPDATE release_groups SET monitored = false WHERE artist_id = $1").bind(c.id).execute(&mut *tx).await?;
        }
        let Some(tags) = &tags else { continue };
        let sql = match apply {
            "remove" => "DELETE FROM artist_tags WHERE artist_id = $1 AND tag_id = ANY($2)",
            _ => "INSERT INTO artist_tags SELECT $1, unnest($2::bigint[]) ON CONFLICT DO NOTHING",
        };
        if apply == "replace" {
            sqlx::query("DELETE FROM artist_tags WHERE artist_id = $1").bind(c.id).execute(&mut *tx).await?;
        }
        sqlx::query(sql).bind(c.id).bind(tags).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(resources(db, fixed, Some(ids)).await?)
}

async fn update(State(s): State<AppState>, Path(id): Path<i64>, Body(body): Body) -> Answer {
    let fixed = Fixed::load(&s.db).await?;
    let Some(current) = resources(&s.db, &fixed, Some(&[id])).await?.into_iter().next() else { return Ok(missing()) };
    if body["path"].as_str().is_some_and(|p| !p.is_empty() && current["path"] != p.trim_end_matches('/')) {
        return Ok(bad("Path", "Zuppa names folders itself; use Rename files in Zuppa"));
    }
    let saved = edit(&s.db, &fixed, &[id], &body, "replace").await?;
    Ok((StatusCode::ACCEPTED, Json(saved.into_iter().next())).into_response())
}

async fn editor(State(s): State<AppState>, Body(body): Body) -> Answer {
    let ids = id_list(&body, "artistIds")?;
    let apply = choice(&body, "applyTags", &["add", "remove", "replace"])?.unwrap_or("add");
    if ids.is_empty() {
        return Ok(bad("artistIds", "artistIds is required"));
    }
    let saved = edit(&s.db, &Fixed::load(&s.db).await?, &ids, &body, apply).await?;
    Ok((StatusCode::ACCEPTED, Json(saved)).into_response())
}

/// Zuppa deletes music only after showing it to the user.
pub(super) fn keep_files(q: &Q) -> Result<(), Fail> {
    if q.flag("deleteFiles", false)? {
        return Err(Fail(bad("deleteFiles", "Zuppa doesn't delete music files through this API; delete them in Zuppa")));
    }
    Ok(())
}

/// Removes the artist with its albums; the files stay. Refused while a download isn't settled: its row would go too,
/// and a program can't ask the user first, as the page does.
async fn remove(State(s): State<AppState>, Path(id): Path<i64>, q: Q) -> Answer {
    keep_files(&q)?;
    let done = sqlx::query(
        "DELETE FROM artists a WHERE id = $1 AND NOT EXISTS (SELECT 1 FROM downloads d JOIN release_groups r ON r.id = d.release_group_id
           WHERE r.artist_id = a.id AND d.state NOT IN ('imported', 'failed'))",
    )
    .bind(id)
    .execute(&s.db)
    .await?;
    if done.rows_affected() > 0 {
        return Ok(Json(json!({})).into_response());
    }
    let there: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM artists WHERE id = $1)").bind(id).fetch_one(&s.db).await?;
    Ok(if there {
        bad("id", "This artist has a download that is running or waiting for you. Finish or remove it on Zuppa's Downloads page first")
    } else {
        missing()
    })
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
        assert_eq!(
            a["statistics"],
            json!({ "albumCount": 0, "trackFileCount": 0, "trackCount": 0, "totalTrackCount": 0, "sizeOnDisk": 0, "percentOfTracks": 0.0 })
        );
        assert_eq!(api.get(&format!("artist?mbId={}", a["mbId"].as_str().unwrap())).await, json!([a]));
        assert_eq!(api.get("artist?mbId=other").await, json!([]));
        assert_eq!(api.call("GET", "artist/999", Value::Null).await.0, 404);
    }

    #[test]
    fn term_with_an_id() {
        let id = "f27ec8db-af05-4f36-916e-3d57f91ecf5e";
        for t in [format!("lidarr:{id}"), format!("lidarrid: {id}"), format!("MBID:{id}"), id.to_owned()] {
            assert_eq!(mbid_term(&t).map(|u| u.to_string()).as_deref(), Some(id), "{t}");
        }
        assert_eq!((mbid_term("Daft Punk"), mbid_term("lidarr:x")), (None, None));
    }

    async fn state(db: &PgPool, artist: i64) -> (bool, Vec<bool>, Vec<i64>) {
        (
            sqlx::query_scalar("SELECT monitor_new FROM artists WHERE id = $1").bind(artist).fetch_one(db).await.unwrap(),
            sqlx::query_scalar("SELECT monitored FROM release_groups WHERE artist_id = $1 ORDER BY id").bind(artist).fetch_all(db).await.unwrap(),
            sqlx::query_scalar("SELECT tag_id FROM artist_tags WHERE artist_id = $1 ORDER BY tag_id").bind(artist).fetch_all(db).await.unwrap(),
        )
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn unchanged_artist_changes_nothing(db: PgPool) {
        let api = Api::new(&db).await;
        let (id, _) = album(&db, "A", "2019").await;
        let other = album_of(&db, id, "B", "").await;
        sqlx::query("UPDATE release_groups SET monitored = false WHERE id = $1").bind(other).execute(&db).await.unwrap();
        let tag = api.call("POST", "tag", json!({ "label": "x" })).await.1["id"].as_i64().unwrap();
        sqlx::query("INSERT INTO artist_tags VALUES ($1, $2)").bind(id).bind(tag).execute(&db).await.unwrap();
        let before = state(&db, id).await;
        let path = format!("artist/{id}");
        let shown = api.get(&path).await;
        assert_eq!(api.call("PUT", &path, shown.clone()).await, (202, shown));
        assert_eq!(state(&db, id).await, before);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn turning_an_artist_off_and_on(db: PgPool) {
        let api = Api::new(&db).await;
        let (id, _) = album(&db, "A", "2019").await;
        let path = format!("artist/{id}");
        let (status, v) = api.call("PUT", &path, json!({ "monitored": false })).await;
        assert_eq!((status, &v["monitored"]), (202, &json!(false)));
        assert_eq!(state(&db, id).await, (false, vec![false], vec![]));
        // Nothing would be monitored, so it can't read as monitored.
        assert_eq!(api.call("PUT", &path, json!({ "monitored": true, "monitorNewItems": "none" })).await.0, 400);
        assert_eq!(api.call("PUT", &path, json!({ "monitored": true, "monitorNewItems": "all" })).await.0, 202);
        assert_eq!(state(&db, id).await, (true, vec![false], vec![]));
        assert_eq!(api.call("PUT", &path, json!({ "monitorNewItems": "bogus" })).await.0, 400);
        assert_eq!(api.call("PUT", &path, json!({ "path": "/elsewhere/A" })).await.0, 400);
        assert_eq!(api.call("PUT", &path, json!({ "qualityProfileId": 999 })).await.0, 400);
        assert_eq!(api.call("PUT", "artist/999", json!({})).await.0, 404);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn editor_checks_everything_first(db: PgPool) {
        let api = Api::new(&db).await;
        let ((a, _), (b, _)) = (album(&db, "A", "").await, album(&db, "B", "").await);
        let tag = api.call("POST", "tag", json!({ "label": "x" })).await.1["id"].as_i64().unwrap();
        sqlx::query("UPDATE release_groups SET monitored = false WHERE artist_id = $1").bind(b).execute(&db).await.unwrap();
        // B has nothing to monitor, so A must not change either.
        assert_eq!(api.call("PUT", "artist/editor", json!({ "artistIds": [a, b], "monitored": true, "tags": [tag] })).await.0, 400);
        assert_eq!(api.call("PUT", "artist/editor", json!({ "artistIds": [a], "tags": [999] })).await.0, 400);
        assert_eq!(state(&db, a).await, (false, vec![true], vec![]));
        assert_eq!(api.call("PUT", "artist/editor", json!({ "artistIds": [a, b], "monitorNewItems": "new", "tags": [tag] })).await.0, 202);
        assert_eq!((state(&db, a).await, state(&db, b).await), ((true, vec![true], vec![tag]), (true, vec![false], vec![tag])));
        assert_eq!(api.call("PUT", "artist/editor", json!({ "artistIds": [a], "tags": [tag], "applyTags": "remove" })).await.0, 202);
        assert_eq!(state(&db, a).await.2, Vec::<i64>::new());
        assert_eq!(api.call("PUT", "artist/editor", json!({ "artistIds": [b], "tags": [], "applyTags": "replace" })).await.0, 202);
        assert_eq!(state(&db, b).await.2, Vec::<i64>::new());
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn removing_keeps_files(db: PgPool) {
        let api = Api::new(&db).await;
        let (id, alb) = album(&db, "A", "2019").await;
        let file = std::env::temp_dir().join(format!("zuppa-api-{}.mp3", uuid::Uuid::new_v4()));
        std::fs::write(&file, b"x").unwrap();
        sqlx::query("INSERT INTO files (path, size, format, release_group_id) VALUES ($1, 1, 'mp3', $2)")
            .bind(file.to_str())
            .bind(alb)
            .execute(&db)
            .await
            .unwrap();
        let path = format!("artist/{id}");
        assert_eq!(api.call("DELETE", &format!("{path}?deleteFiles=true"), Value::Null).await.0, 400);
        assert_eq!(api.call("GET", &path, Value::Null).await.0, 200);
        assert_eq!(api.call("DELETE", &format!("{path}?deleteFiles=false&addImportListExclusion=true"), Value::Null).await.0, 200);
        assert_eq!(api.call("GET", &path, Value::Null).await.0, 404);
        assert!(file.exists());
        std::fs::remove_file(file).unwrap();
        assert_eq!(api.call("DELETE", &path, Value::Null).await.0, 404);
    }

    /// Its row holds the way to replace or discard staged files, perhaps the only copy of an upload.
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn artist_with_unfinished_download_stays(db: PgPool) {
        let api = Api::new(&db).await;
        let (id, alb) = album(&db, "A", "2019").await;
        let path = format!("artist/{id}");
        sqlx::query("INSERT INTO downloads (release_group_id, title) VALUES ($1, 'A')").bind(alb).execute(&db).await.unwrap();
        for state in ["downloading", "review", "upgrade"] {
            sqlx::query("UPDATE downloads SET state = $1").bind(state).execute(&db).await.unwrap();
            assert_eq!(api.call("DELETE", &path, Value::Null).await.0, 400, "{state}");
        }
        assert_eq!(api.call("GET", &path, Value::Null).await.0, 200);
        sqlx::query("UPDATE downloads SET state = 'imported'").execute(&db).await.unwrap();
        assert_eq!(api.call("DELETE", &path, Value::Null).await.0, 200);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn refused_additions(db: PgPool) {
        let api = Api::new(&db).await;
        let (id, _) = album(&db, "A", "2019").await;
        let mbid = api.get(&format!("artist/{id}")).await["foreignArtistId"].clone();
        let (status, e) = api.call("POST", "artist", json!({ "foreignArtistId": mbid })).await;
        assert_eq!((status, &e[0]["errorMessage"]), (400, &json!("This artist has already been added.")));
        // None of these gets as far as the metadata source.
        let new = uuid::Uuid::new_v4();
        for wrong in [
            json!({}),
            json!({ "foreignArtistId": "x" }),
            json!({ "foreignArtistId": new, "rootFolderPath": "/other" }),
            json!({ "foreignArtistId": new, "path": "/music/../etc" }),
            json!({ "foreignArtistId": new, "path": "/musical/A" }),
            json!({ "foreignArtistId": new, "tags": [999] }),
            json!({ "foreignArtistId": new, "addOptions": { "monitor": "unknown" } }),
        ] {
            assert_eq!(api.call("POST", "artist", wrong.clone()).await.0, 400, "{wrong}");
        }
        assert_eq!(api.call("GET", "artist/lookup", Value::Null).await.0, 400);
    }

    #[test]
    fn what_an_addition_monitors() {
        let of = |v: Value| Adding::parse(&v, "all").ok().map(|a| (a.option, a.monitor_new));
        assert_eq!(of(json!({ "monitored": true })), Some(("all".into(), true)));
        assert_eq!(of(json!({ "monitored": true, "monitorNewItems": "none", "addOptions": { "monitor": "latest" } })), Some(("latest".into(), false)));
        // An unmonitored artist downloads nothing in Lidarr, whatever the options say.
        assert_eq!(of(json!({ "monitored": false, "monitorNewItems": "all", "addOptions": { "monitor": "all" } })), Some(("none".into(), false)));
    }

    /// Lidarr also takes enums by number and names in any case; Ombi sends both.
    #[test]
    fn what_ombi_asks_for() {
        let album = "6e335887-60ba-38f0-95af-fae7774336bf";
        let body =
            Body::parse(format!(r#"{{"monitored": true, "addOptions": {{"monitor": 3, "monitored": true, "AlbumsToMonitor": ["{album}"]}}}}"#).as_bytes())
                .ok()
                .unwrap();
        let a = Adding::parse(&body, "all").ok().unwrap();
        assert_eq!((a.option.as_str(), a.only), ("none", vec![album.parse().unwrap()]));
        let of = |v: Value| Adding::parse(&v, "all").ok().map(|a| (a.option, a.monitor_new));
        assert_eq!(of(json!({ "monitorNewItems": 1, "addOptions": { "monitor": 4 } })), Some(("latest".into(), false)));
        for wrong in [
            json!({ "addOptions": { "monitor": 7 } }),
            json!({ "addOptions": { "monitor": true } }),
            json!({ "monitorNewItems": 9 }),
            json!({ "monitored": "no" }),
            json!({ "addOptions": { "albumsToMonitor": ["x"] } }),
        ] {
            assert_eq!(of(wrong.clone()), None, "{wrong}");
        }
    }

    #[test]
    fn found_artist_is_valid() {
        let hit = Artist {
            id: uuid::Uuid::new_v4().to_string(),
            name: "A".into(),
            sort_name: "A".into(),
            disambiguation: String::new(),
            country: None,
            image: Some("https://x/a.jpg".into()),
        };
        let v = found(&hit, &Fixed { root: "/music".into(), quality: 1 });
        assert_matches("ArtistResource", &v);
        assert_eq!((&v["id"], &v["monitored"], &v["remotePoster"]), (&json!(0), &json!(false), &json!("https://x/a.jpg")));
    }
}
