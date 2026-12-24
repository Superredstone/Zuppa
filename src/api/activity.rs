//! The queue, history, wanted lists and calendar in Lidarr's format.
use std::collections::HashMap;

use super::{albums::Which, *};
use crate::{
    downloads::{self, DownloadRow, NEEDS_CHECK},
    sources::{qbittorrent::Torrent, torznab::Quality},
    wanted,
};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/queue", get(queue))
        .route("/queue/{id}", axum::routing::delete(remove))
        .route("/queue/bulk", axum::routing::delete(remove_many))
        .route("/queue/details", get(details))
        .route("/queue/status", get(queue_status))
        .route("/history", get(history))
        .route("/history/artist", get(artist_history))
        .route("/history/since", get(history_since))
        .route("/wanted/missing", get(wanted_missing))
        .route("/wanted/cutoff", get(wanted_cutoff))
        .route("/calendar", get(calendar))
}

/// Resources by id, to put into others.
fn index(all: Vec<Value>) -> HashMap<i64, Value> {
    all.into_iter().filter_map(|v| Some((v["id"].as_i64()?, v))).collect()
}

fn ids(records: &[Value], key: &str) -> Vec<i64> {
    records.iter().filter_map(|r| r[key].as_i64()).collect()
}

/// Adds the artist and album of each record when the request asks for them.
async fn include(db: &PgPool, q: &Q, records: &mut [Value]) -> Result<(), Fail> {
    if q.flag("includeArtist", false)? {
        let artists = index(super::artists::resources(db, Some(&ids(records, "artistId"))).await?);
        records.iter_mut().for_each(|r| r["artist"] = json!(r["artistId"].as_i64().and_then(|id| artists.get(&id))));
    }
    if q.flag("includeAlbum", false)? {
        let albums = index(super::albums::resources(db, Which::Ids(&ids(records, "albumId"))).await?);
        records.iter_mut().for_each(|r| r["album"] = json!(r["albumId"].as_i64().and_then(|id| albums.get(&id))));
    }
    Ok(())
}

// ---- Queue ----

/// Seconds as Lidarr writes them: `[days.]hh:mm:ss`.
fn span(secs: i64) -> String {
    let days = if secs >= 86_400 { format!("{}.", secs / 86_400) } else { String::new() };
    format!("{days}{:02}:{:02}:{:02}", secs / 3600 % 24, secs / 60 % 60, secs % 60)
}

/// A download that isn't settled. `offline`: a client couldn't be asked.
fn item(d: &DownloadRow, t: Option<&Torrent>, offline: bool, q: &Quality) -> Value {
    let message = Some(d.message.as_str()).filter(|m| !m.is_empty());
    let (status, state, health, message) = match (d.state.as_str(), t) {
        ("review", _) => ("completed", "importBlocked", "warning", message),
        ("upgrade", _) => ("completed", "importPending", "ok", Some("Confirm the replacement on Zuppa's Downloads page")),
        ("failed", _) => ("failed", "downloadFailed", "error", message),
        (_, Some(t)) => match t.status() {
            _ if t.done() => ("completed", "importPending", "ok", message),
            "Error" => ("warning", "downloading", "error", Some("The download client reports an error")),
            "Stalled" => ("warning", "downloading", "warning", Some("The download is stalled")),
            "Paused" => ("paused", "downloading", "ok", message),
            "Queued" => ("queued", "downloading", "ok", message),
            _ => ("downloading", "downloading", "ok", message),
        },
        (_, None) if offline => ("downloadClientUnavailable", "downloading", "warning", Some("A download client can't be reached")),
        (_, None) if d.left_behind(Utc::now()) => ("warning", "downloading", "warning", Some("No download client has this download")),
        (_, None) => ("queued", "downloading", "ok", message),
    };
    let size = t.map_or(0, |t| t.size);
    let left = t.map_or(0.0, |t| (size as f64 * (1.0 - t.progress)).round());
    let mut v = json!({
        "id": d.id, "artistId": d.artist_id, "albumId": d.album_id, "title": d.title, "size": size, "sizeleft": left, "added": time(d.added_at),
        "status": status, "trackedDownloadState": state, "trackedDownloadStatus": health, "errorMessage": message,
        "statusMessages": message.iter().map(|m| json!({ "title": d.title, "messages": [m] })).collect::<Vec<_>>(),
        "quality": super::albums::quality(q.detect(&d.title)), "customFormats": [], "customFormatScore": 0,
        "protocol": if d.hash.is_empty() { "unknown" } else { "torrent" }, "downloadId": d.hash.to_uppercase(), "downloadClient": d.client,
        "outputPath": t.map(|t| t.content_path.as_str()), "downloadForced": false,
    });
    // qBittorrent says 8640000 when it doesn't know.
    if let Some(eta) = t.map(|t| t.eta).filter(|eta| (0..8_640_000).contains(eta) && status == "downloading") {
        v["timeleft"] = json!(span(eta));
        v["estimatedCompletionTime"] = json!(time(Utc::now() + chrono::TimeDelta::seconds(eta)));
    }
    v
}

/// Downloads in progress or waiting for the user, oldest first.
async fn items(db: &PgPool) -> Result<Vec<Value>, Fail> {
    let (held, gone, errors) = downloads::tracked(db).await?;
    let quality = crate::settings::default_quality(db).await?;
    let rows = held.into_iter().filter_map(|(t, d)| Some((d?, Some(t)))).chain(gone.into_iter().map(|d| (d, None)));
    let mut rows: Vec<_> = rows.filter(|(d, _)| d.needs_check || ["downloading", "upgrade"].contains(&d.state.as_str())).collect();
    rows.sort_by_key(|(d, _)| d.id);
    Ok(rows.iter().map(|(d, t)| item(d, t.as_ref(), !errors.is_empty(), &quality)).collect())
}

async fn queue(State(s): State<AppState>, q: Q) -> Answer {
    let p = Paging::new(&q, &["added", "title", "size", "sizeleft", "status"], false)?;
    let artists = q.ids("artistIds")?;
    let mut all = items(&s.db).await?;
    all.retain(|v| artists.is_empty() || artists.iter().any(|a| v["artistId"] == *a));
    all.sort_by(|a, b| {
        let (a, b) = (&a[&p.key], &b[&p.key]);
        let order = a.as_f64().partial_cmp(&b.as_f64()).filter(|o| o.is_ne()).unwrap_or_else(|| a.as_str().cmp(&b.as_str()));
        if p.descending { order.reverse() } else { order }
    });
    let total = all.len() as i64;
    let mut page: Vec<Value> = all.into_iter().skip(p.offset() as usize).take(p.size as usize).collect();
    include(&s.db, &q, &mut page).await?;
    Ok(p.answer(total, page))
}

async fn details(State(s): State<AppState>, q: Q) -> Answer {
    let (artist, albums) = (q.id("artistId")?, q.ids("albumIds")?);
    let mut all = items(&s.db).await?;
    all.retain(|v| artist.is_none_or(|a| v["artistId"] == a) && (albums.is_empty() || albums.iter().any(|a| v["albumId"] == *a)));
    include(&s.db, &q, &mut all).await?;
    Ok(Json(all).into_response())
}

async fn queue_status(State(s): State<AppState>) -> Answer {
    let all = items(&s.db).await?;
    let any = |status: &str| all.iter().any(|v| v["trackedDownloadStatus"] == status);
    Ok(Json(json!({
        "id": 1, "totalCount": all.len(), "count": all.len(), "unknownCount": 0, "errors": any("error"), "warnings": any("warning"),
        "unknownErrors": false, "unknownWarnings": false,
    }))
    .into_response())
}

async fn remove(State(s): State<AppState>, Path(id): Path<i64>, q: Q) -> Answer {
    take_out(&s.db, &[id], &q).await
}

async fn remove_many(State(s): State<AppState>, q: Q, Body(body): Body) -> Answer {
    let ids = id_list(&body, "ids")?;
    if ids.is_empty() { Ok(bad("ids", "ids is required")) } else { take_out(&s.db, &ids, &q).await }
}

/// Takes downloads out of the queue; what they downloaded stays on disk, unlike in Lidarr.
async fn take_out(db: &PgPool, ids: &[i64], q: &Q) -> Answer {
    let (off, block, no_search) = (q.flag("removeFromClient", true)?, q.flag("blocklist", false)?, q.flag("skipRedownload", false)?);
    if q.flag("changeCategory", false)? {
        return Ok(bad("changeCategory", "Zuppa doesn't change categories: that can move files"));
    }
    // Only what the queue shows: removing a settled row would undo a block or lose history.
    let rows: Vec<(i64, i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT d.id, d.release_group_id, d.state FROM downloads d WHERE d.id = ANY($1) AND (d.state IN ('downloading', 'upgrade') OR {NEEDS_CHECK})"
    )))
    .bind(ids)
    .fetch_all(db)
    .await?;
    if ids.iter().any(|id| !rows.iter().any(|r| r.0 == *id)) {
        return Ok(missing());
    }
    if rows.iter().any(|r| r.2 == "upgrade") {
        return Ok(bad("id", "An upgrade waits for you: replace or discard it on Zuppa's Downloads page"));
    }
    // Spawned so that a program hanging up can't stop it halfway.
    let db = db.clone();
    tokio::spawn(async move {
        let (mut albums, mut refused) = (Vec::new(), Ok(()));
        for (id, album, state) in rows {
            match downloads::forget(&db, id, &state, !off, block, false).await {
                // It finished importing meanwhile: the others still go.
                Err(e) if e.is::<crate::custom::Refused>() => refused = Err(e),
                done => {
                    done?;
                    albums.push(album);
                }
            }
        }
        if block && !no_search && !albums.is_empty() {
            super::commands::search(db, albums);
        }
        refused
    })
    .await??;
    Ok(Json(json!({})).into_response())
}

// ---- History ----

/// Lidarr's event numbers, for the events Zuppa has.
const EVENTS: [(&str, &str); 4] = [("1", "grabbed"), ("4", "downloadFailed"), ("8", "downloadImported"), ("10", "downloadIgnored")];

/// One event per download, dated when it was added: Zuppa doesn't store when it was imported or failed.
const HISTORY: &str = "FROM (
    SELECT d.id, d.release_group_id AS album_id, r.artist_id, d.title, d.message, d.hash, d.added_at,
           CASE WHEN d.state = 'imported' THEN 'downloadImported' WHEN d.state = 'failed' AND d.message = 'Ignored' THEN 'downloadIgnored'
                WHEN d.state = 'failed' THEN 'downloadFailed' ELSE 'grabbed' END AS event
    FROM downloads d JOIN release_groups r ON r.id = d.release_group_id) h
    WHERE ($1 = '{}'::text[] OR event = ANY($1)) AND ($2 = '{}'::bigint[] OR artist_id = ANY($2)) AND ($3::bigint IS NULL OR album_id = $3)
      AND ($4::timestamptz IS NULL OR added_at >= $4) AND ($5::text IS NULL OR hash = lower($5))";

#[derive(sqlx::FromRow)]
struct Event {
    id: i64,
    album_id: i64,
    artist_id: i64,
    title: String,
    message: String,
    hash: String,
    added_at: DateTime<Utc>,
    event: String,
}

/// (how many match, the asked page of them); `page` is (descending, size, offset).
async fn events(db: &PgPool, q: &Q, artists: &[i64], since: Option<DateTime<Utc>>, page: (bool, i64, i64)) -> Result<(i64, Vec<Value>), Fail> {
    let mut names = Vec::new();
    for asked in q.list("eventType") {
        // An event Zuppa doesn't have matches nothing.
        names.push(EVENTS.iter().find(|(n, name)| *n == asked || name.eq_ignore_ascii_case(asked)).map_or("none", |e| e.1));
    }
    let (album, hash) = (q.id("albumId")?, q.text("downloadId"));
    let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) {HISTORY}")))
        .bind(&names)
        .bind(artists)
        .bind(album)
        .bind(since)
        .bind(hash)
        .fetch_one(db)
        .await?;
    let direction = if page.0 { "DESC" } else { "ASC" };
    let rows: Vec<Event> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT h.* {HISTORY} ORDER BY added_at {direction}, id {direction} LIMIT $6 OFFSET $7")))
            .bind(&names)
            .bind(artists)
            .bind(album)
            .bind(since)
            .bind(hash)
            .bind(page.1)
            .bind(page.2)
            .fetch_all(db)
            .await?;
    let quality = crate::settings::default_quality(db).await?;
    let mut records: Vec<Value> = rows
        .iter()
        .map(|e| {
            json!({
                "id": e.id, "albumId": e.album_id, "artistId": e.artist_id, "trackId": 0, "sourceTitle": e.title, "date": time(e.added_at),
                "quality": super::albums::quality(quality.detect(&e.title)), "customFormats": [], "customFormatScore": 0, "qualityCutoffNotMet": false,
                "downloadId": e.hash.to_uppercase(), "eventType": e.event, "data": { "message": e.message },
            })
        })
        .collect();
    include(db, q, &mut records).await?;
    Ok((total, records))
}

async fn history(State(s): State<AppState>, q: Q) -> Answer {
    let p = Paging::new(&q, &["date"], true)?;
    let (total, records) = events(&s.db, &q, &q.ids("artistIds")?, None, (p.descending, p.size, p.offset())).await?;
    Ok(p.answer(total, records))
}

async fn artist_history(State(s): State<AppState>, q: Q) -> Answer {
    let Some(artist) = q.id("artistId")? else { return Ok(bad("artistId", "artistId is required")) };
    Ok(Json(events(&s.db, &q, &[artist], None, (true, i64::MAX, 0)).await?.1).into_response())
}

async fn history_since(State(s): State<AppState>, q: Q) -> Answer {
    let Some(date) = when(&q, "date")? else { return Ok(bad("date", "date is required")) };
    Ok(Json(events(&s.db, &q, &[], Some(date), (false, i64::MAX, 0)).await?.1).into_response())
}

// ---- Wanted and calendar ----

const ALBUM_KEYS: [&str; 3] = ["albums.releaseDate", "albums.title", "artists.sortName"];

/// The asked page of these albums.
async fn album_page(db: &PgPool, p: &Paging, ids: &[i64]) -> Answer {
    let column = match p.key.as_str() {
        "albums.title" => "r.title",
        "artists.sortName" => "a.sort_name",
        _ => "r.first_release_date",
    };
    let direction = if p.descending { "DESC" } else { "ASC" };
    let page: Vec<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT r.id FROM release_groups r JOIN artists a ON a.id = r.artist_id WHERE r.id = ANY($1) ORDER BY {column} {direction}, r.id LIMIT $2 OFFSET $3"
    )))
    .bind(ids)
    .bind(p.size)
    .bind(p.offset())
    .fetch_all(db)
    .await?;
    let mut albums = index(super::albums::resources(db, Which::Ids(&page)).await?);
    Ok(p.answer(ids.len() as i64, page.iter().filter_map(|id| albums.remove(id)).collect()))
}

/// Released albums without files.
async fn wanted_missing(State(s): State<AppState>, q: Q) -> Answer {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM release_groups r WHERE monitored = $1 AND first_release_date <> '' AND first_release_date <= to_char(now(), 'YYYY-MM-DD')
           AND NOT EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id)",
    )
    .bind(q.flag("monitored", true)?)
    .fetch_all(&s.db)
    .await?;
    album_page(&s.db, &Paging::new(&q, &ALBUM_KEYS, true)?, &ids).await
}

async fn wanted_cutoff(State(s): State<AppState>, q: Q) -> Answer {
    let ids = wanted::upgrade_ids(&s.db, q.flag("monitored", true)?).await?;
    album_page(&s.db, &Paging::new(&q, &ALBUM_KEYS, true)?, &ids).await
}

/// Albums with a full date in the range, both days included; Lidarr's default range is today and the next two days.
async fn calendar(State(s): State<AppState>, q: Q) -> Answer {
    let start = when(&q, "start")?.unwrap_or_else(Utc::now);
    let end = when(&q, "end")?.unwrap_or(start + chrono::TimeDelta::days(2));
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM release_groups WHERE (monitored OR $3) AND length(first_release_date) = 10 AND first_release_date BETWEEN $1 AND $2",
    )
    .bind(start.format("%Y-%m-%d").to_string())
    .bind(end.format("%Y-%m-%d").to_string())
    .bind(q.flag("unmonitored", false)?)
    .fetch_all(&s.db)
    .await?;
    Ok(Json(super::albums::resources(&s.db, Which::Ids(&ids)).await?).into_response())
}

#[cfg(test)]
mod tests {
    use super::{super::tests::*, *};

    /// A download of `album`; its client can't be reached.
    async fn download(db: &PgPool, album: i64, state: &str, message: &str) -> i64 {
        sqlx::query("INSERT INTO download_clients (kind, name, url) VALUES ('qbittorrent', 'Offline', 'http://127.0.0.1:1') ON CONFLICT DO NOTHING")
            .execute(db)
            .await
            .unwrap();
        sqlx::query_scalar(
            "INSERT INTO downloads (release_group_id, title, state, message, client_id, link, hash)
             VALUES ($1, 'A - Album FLAC', $2, $3, (SELECT id FROM download_clients), 'magnet:x', 'abc') RETURNING id",
        )
        .bind(album)
        .bind(state)
        .bind(message)
        .fetch_one(db)
        .await
        .unwrap()
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn queue_works_with_client_offline(db: PgPool) {
        let api = Api::new(&db).await;
        let (artist, first) = album(&db, "A", "2019").await;
        let ids = [
            first,
            album_of(&db, artist, "B", "").await,
            album_of(&db, artist, "C", "").await,
            album_of(&db, artist, "D", "").await,
            album_of(&db, artist, "E", "").await,
        ];
        for (id, (state, message)) in
            ids.iter().zip([("downloading", ""), ("review", "Two albums"), ("upgrade", ""), ("failed", "Broken"), ("failed", "Ignored")])
        {
            download(&db, *id, state, message).await;
        }
        download(&db, first, "imported", "").await;
        let q = api.valid("queue?includeArtist=true&includeAlbum=true&sortKey=added&sortDirection=ascending", "QueueResourcePagingResource").await;
        assert_eq!(q["totalRecords"], 4, "imported and ignored downloads are settled");
        let of = |i: usize| {
            (
                q["records"][i]["status"].as_str().unwrap(),
                q["records"][i]["trackedDownloadState"].as_str().unwrap(),
                q["records"][i]["trackedDownloadStatus"].as_str().unwrap(),
            )
        };
        assert_eq!(of(0), ("downloadClientUnavailable", "downloading", "warning"));
        assert_eq!(of(1), ("completed", "importBlocked", "warning"));
        assert_eq!(of(2), ("completed", "importPending", "ok"));
        assert_eq!(of(3), ("failed", "downloadFailed", "error"));
        assert_eq!((&q["records"][1]["errorMessage"], &q["records"][0]["downloadId"]), (&json!("Two albums"), &json!("ABC")));
        assert_eq!((&q["records"][0]["artist"]["id"], &q["records"][0]["album"]["id"]), (&json!(artist), &json!(first)));
        assert_eq!(api.valid("queue?pageSize=3&page=2", "QueueResourcePagingResource").await["records"].as_array().unwrap().len(), 1);
        assert_eq!(api.valid(&format!("queue/details?albumIds={first}"), "QueueResource").await.as_array().unwrap().len(), 1);
        let s = api.valid("queue/status", "QueueStatusResource").await;
        assert_eq!((&s["totalCount"], &s["errors"], &s["warnings"]), (&json!(4), &json!(true), &json!(true)));
    }

    #[test]
    fn time_left() {
        assert_eq!((span(59).as_str(), span(3_725).as_str(), span(90_061).as_str()), ("00:00:59", "01:02:05", "1.01:01:01"));
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn removing_from_the_queue(db: PgPool) {
        let api = Api::new(&db).await;
        let (_, id) = album(&db, "A", "2019").await;
        let rows = async || -> Vec<(String, String)> { sqlx::query_as("SELECT state, message FROM downloads ORDER BY id").fetch_all(&db).await.unwrap() };
        let staged = download(&db, id, "upgrade", "").await;
        assert_eq!(api.call("DELETE", &format!("queue/{staged}"), Value::Null).await.0, 400);
        sqlx::query("DELETE FROM downloads").execute(&db).await.unwrap();

        let d = download(&db, id, "review", "x").await;
        // The client can't be reached, so nothing may be forgotten.
        assert_eq!(api.call("DELETE", &format!("queue/{d}"), Value::Null).await.0, 503);
        assert_eq!(rows().await, [("review".to_owned(), "x".to_owned())]);
        // Without a client there is nothing to take it off.
        sqlx::query("DELETE FROM download_clients").execute(&db).await.unwrap();
        assert_eq!(api.call("DELETE", &format!("queue/{d}?changeCategory=true"), Value::Null).await.0, 400);
        assert_eq!(api.call("DELETE", &format!("queue/{d}?blocklist=true&skipRedownload=true"), Value::Null).await.0, 200);
        assert_eq!(rows().await, [("failed".to_owned(), "Ignored".to_owned())]);
        // Settled now: asking again must not undo the block.
        assert_eq!(api.call("DELETE", &format!("queue/{d}"), Value::Null).await.0, 404);
        assert_eq!(rows().await.len(), 1);
        let d: i64 = sqlx::query_scalar("INSERT INTO downloads (release_group_id, title) VALUES ($1, 'A') RETURNING id").bind(id).fetch_one(&db).await.unwrap();
        assert_eq!(api.call("DELETE", "queue/bulk", json!({ "ids": [d, 999] })).await.0, 404);
        assert_eq!(rows().await.len(), 2);
        assert_eq!(api.call("DELETE", "queue/bulk", json!({ "ids": [d] })).await.0, 200);
        assert_eq!(rows().await.len(), 1);
        assert_eq!(api.call("DELETE", "queue/999", Value::Null).await.0, 404);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn hanging_up_does_not_stop_a_removal(db: PgPool) {
        let (_, id) = album(&db, "A", "2019").await;
        let ids: Vec<i64> = sqlx::query_scalar("INSERT INTO downloads (release_group_id, title) VALUES ($1, 'A'), ($1, 'B'), ($1, 'C') RETURNING id")
            .bind(id)
            .fetch_all(&db)
            .await
            .unwrap();
        // An import is running, and the program gives up while the removal waits for it.
        let import = downloads::IMPORTING.lock().await;
        let q = Q(vec![("blocklist".into(), "true".into()), ("skipRedownload".into(), "true".into())]);
        assert!(tokio::time::timeout(std::time::Duration::from_secs(1), take_out(&db, &ids, &q)).await.is_err());
        drop(import);
        for _ in 0..100 {
            if sqlx::query_scalar::<_, i64>("SELECT count(*) FROM downloads WHERE message = 'Ignored'").fetch_one(&db).await.unwrap() == 3 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the downloads were not removed");
    }

    /// A download that finishes importing while a bulk removal waits stays; the others still go.
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn bulk_removal_spares_a_finished_import(db: PgPool) {
        let (_, id) = album(&db, "A", "2019").await;
        let ids: Vec<i64> = sqlx::query_scalar("INSERT INTO downloads (release_group_id, title) VALUES ($1, 'A'), ($1, 'B'), ($1, 'C') RETURNING id")
            .bind(id)
            .fetch_all(&db)
            .await
            .unwrap();
        let import = downloads::IMPORTING.lock().await;
        let (db2, asked) = (db.clone(), ids.clone());
        let removal = tokio::spawn(async move { take_out(&db2, &asked, &Q(Vec::new())).await });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        // The second one, which the removal hasn't reached yet.
        sqlx::query("UPDATE downloads SET state = 'imported' WHERE id = $1").bind(ids[1]).execute(&db).await.unwrap();
        drop(import);
        let status = removal.await.unwrap().unwrap_or_else(IntoResponse::into_response).status();
        let left: Vec<(i64, String)> = sqlx::query_as("SELECT id, state FROM downloads").fetch_all(&db).await.unwrap();
        assert_eq!((status.as_u16(), left), (400, vec![(ids[1], "imported".to_owned())]));
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn history(db: PgPool) {
        let api = Api::new(&db).await;
        let (artist, id) = album(&db, "A", "2019").await;
        for state in ["downloading", "imported", "failed"] {
            download(&db, id, state, "").await;
        }
        let h = api.valid("history?includeArtist=true&includeAlbum=true&sortDirection=ascending", "HistoryResourcePagingResource").await;
        let events = |v: &Value| v.as_array().unwrap().iter().map(|r| r["eventType"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
        assert_eq!(events(&h["records"]), ["grabbed", "downloadImported", "downloadFailed"]);
        assert_eq!(events(&api.get("history?eventType=8").await["records"]), ["downloadImported"]);
        assert_eq!(events(&api.get("history?eventType=downloadFailed").await["records"]), ["downloadFailed"]);
        assert_eq!(api.valid(&format!("history/artist?artistId={artist}"), "HistoryResource").await.as_array().unwrap().len(), 3);
        assert_eq!(api.get("history/since?date=2999-01-01T00:00:00Z").await, json!([]));
        assert_eq!(api.get("history/since?date=2000-01-01").await.as_array().unwrap().len(), 3);
        assert_eq!(api.call("GET", "history/since?date=x", Value::Null).await.0, 400);
        assert_eq!(api.call("GET", "history/artist", Value::Null).await.0, 400);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn missing_is_paged_and_released_only(db: PgPool) {
        let api = Api::new(&db).await;
        let (artist, first) = album(&db, "A", "2019").await;
        let second = album_of(&db, artist, "B", "2020-05").await;
        album_of(&db, artist, "Future", "2999-01-01").await;
        album_of(&db, artist, "Undated", "").await;
        let page = api.valid("wanted/missing?pageSize=1&page=2&sortKey=releaseDate&sortDirection=ascending", "AlbumResourcePagingResource").await;
        assert_eq!((&page["totalRecords"], &page["records"][0]["id"], page["records"].as_array().unwrap().len()), (&json!(2), &json!(second), 1));
        assert_eq!(api.get("wanted/missing?sortKey=albums.title&sortDirection=ascending").await["records"][0]["id"], first);
        assert_eq!(api.get("wanted/missing?sortKey=bogus").await["sortKey"], "albums.releaseDate");
        assert_eq!(api.get("wanted/missing?monitored=false").await["totalRecords"], 0);
        assert_eq!(api.valid("wanted/cutoff", "AlbumResourcePagingResource").await["totalRecords"], 0);
        // An MP3 below a FLAC target.
        sqlx::query("UPDATE quality_profiles SET upgrade_until = (SELECT id FROM formats WHERE name = 'FLAC')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO files (path, size, format, bitrate, release_group_id, match_confidence) VALUES ('/music/a.mp3', 1, 'mp3', 320, $1, 1.0)")
            .bind(first)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(api.get("wanted/cutoff").await["records"][0]["id"], first);
        assert_eq!(api.get("wanted/missing").await["totalRecords"], 1);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn calendar_skips_partial_dates(db: PgPool) {
        let api = Api::new(&db).await;
        let (artist, day) = album(&db, "A", "2027-01-31").await;
        for date in ["2027", "2027-01", "2027-02-01"] {
            album_of(&db, artist, "Other", date).await;
        }
        let found = api.valid("calendar?start=2027-01-01T00:00:00Z&end=2027-01-31T23:59:59Z", "AlbumResource").await;
        assert_eq!((found.as_array().unwrap().len(), &found[0]["id"]), (1, &json!(day)));
        sqlx::query("UPDATE release_groups SET monitored = false").execute(&db).await.unwrap();
        assert_eq!(api.get("calendar?start=2027-01-01&end=2027-01-31").await, json!([]));
        assert_eq!(api.get("calendar?start=2027-01-01&end=2027-01-31&unmonitored=true").await.as_array().unwrap().len(), 1);
        assert_eq!(api.call("GET", "calendar?start=x", Value::Null).await.0, 400);
    }
}
