//! Search results in Lidarr's format, and sending one to a download client.
use super::*;
use crate::{
    library,
    mcp::{Listed, listed_any, remember},
    sources::{
        Outside,
        torznab::{Quality, Release},
    },
};

/// Results per answer; `mcp` remembers the last 500, so several albums can be looked at before picking.
const MAX: usize = 100;

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/release", get(list).post(grab))
}

/// The link is left out on purpose: it can hold the indexer's API key. `weight` is the place in the list, best first.
fn resource(guid: &str, album: i64, weight: usize, score: &Result<i32, String>, r: &Release, q: &Quality) -> Value {
    let torrent = crate::sources::link_client(&r.link).is_none();
    let mut v = json!({
        "guid": guid, "title": r.title, "size": r.size, "indexerId": 0, "indexer": r.indexer, "albumId": album, "releaseWeight": weight,
        "quality": super::albums::quality(q.detect(&r.title)), "approved": score.is_ok(), "rejected": score.is_err(), "temporarilyRejected": false,
        "rejections": score.as_ref().err().into_iter().collect::<Vec<_>>(), "downloadAllowed": true,
        // Soulseek and YouTube are neither a torrent nor Usenet.
        "protocol": if torrent { "torrent" } else { "unknown" }, "customFormats": [], "customFormatScore": 0,
        // Zuppa's sources don't tell when a release came out.
        "publishDate": "0001-01-01T00:00:00Z", "age": 0, "ageHours": 0.0, "ageMinutes": 0.0,
    });
    if let Some(n) = r.seeders {
        v["seeders"] = json!(n);
    }
    v
}

async fn list(State(s): State<AppState>, q: Q) -> Answer {
    let Some(album) = q.id("albumId")? else { return Ok(bad("albumId", "albumId is required")) };
    let there: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM release_groups WHERE id = $1)").bind(album).fetch_one(&s.db).await?;
    if !there {
        return Ok(missing());
    }
    let (found, errors) = library::search_album(&s.db, album).await?;
    // Tags leaving no indexer to search is a choice, not a failure.
    if found.is_empty() && errors.iter().any(|e| e != library::NO_FIT) {
        return Err(Outside(errors.join("; ")).into());
    }
    let quality = crate::settings::album_quality(&s.db, album).await?;
    let releases: Vec<Value> = found
        .into_iter()
        .take(MAX)
        .enumerate()
        .map(|(i, (score, r))| {
            let id = uuid::Uuid::new_v4();
            let v = resource(&id.to_string(), album, i, &score, &r, &quality);
            remember(Listed { id, album, title: r.title, link: r.link });
            v
        })
        .collect();
    Ok(Json(releases).into_response())
}

async fn grab(State(s): State<AppState>, Body(body): Body) -> Answer {
    let Some(guid) = body["guid"].as_str() else { return Ok(bad("guid", "guid is required")) };
    let Some((album, title, link)) = guid.parse().ok().and_then(listed_any) else {
        let message = "Unknown release; list the album's releases again";
        return Ok((StatusCode::NOT_FOUND, Json(json!({ "message": message }))).into_response());
    };
    let shown = json!({ "guid": guid, "title": title, "albumId": album, "indexerId": 0 });
    library::detached(async move { library::send(&s.db, album, &title, &link).await }).await?;
    Ok(Json(shown).into_response())
}

#[cfg(test)]
mod tests {
    use super::{super::tests::*, *};

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn no_indexer_for_the_tags_is_an_empty_list(db: PgPool) {
        let api = Api::new(&db).await;
        let (_, album) = album(&db, "A", "2019").await;
        sqlx::raw_sql(
            "INSERT INTO tags (id, label) VALUES (1, 'rock');
             INSERT INTO indexers (id, name, url) VALUES (1, 'rock', 'http://x/api');
             INSERT INTO indexer_tags VALUES (1, 1);",
        )
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(api.get(&format!("release?albumId={album}")).await, json!([]));
    }
    use crate::sources::torznab::Format;

    fn release() -> Release {
        Release {
            title: "A - Album [FLAC]".into(),
            link: "http://prowlarr/dl?apikey=secret".into(),
            size: 5_000_000_000,
            files: None,
            seeders: Some(3),
            indexer: Some("Nyaa".into()),
        }
    }

    fn fixture() -> Quality {
        let flac = Format { id: 2, name: "FLAC".into(), keywords: vec!["flac".into()], min_mb: None, max_mb: None, fallback: false };
        Quality { formats: vec![flac], allowed: vec![2], upgrade_until: None }
    }

    #[test]
    fn release_is_valid_and_hides_its_link() {
        let v = resource("guid", 7, 1, &Ok(100), &release(), &fixture());
        assert_matches("ReleaseResource", &v);
        assert!(!v.to_string().contains("secret"), "{v}");
        assert_eq!((&v["approved"], &v["rejected"], &v["quality"]["quality"]["name"]), (&json!(true), &json!(false), &json!("FLAC")));
        assert_eq!((&v["guid"], &v["albumId"], &v["seeders"], &v["protocol"]), (&json!("guid"), &json!(7), &json!(3), &json!("torrent")));
    }

    #[test]
    fn rejected_release_says_why() {
        let v = resource("guid", 7, 1, &Err("too big".into()), &release(), &fixture());
        assert_eq!((&v["approved"], &v["rejected"], &v["rejections"]), (&json!(false), &json!(true), &json!(["too big"])));
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn wrong_requests(db: PgPool) {
        let api = Api::new(&db).await;
        let (_, id) = album(&db, "A", "2019").await;
        assert_eq!(api.call("GET", "release", Value::Null).await.0, 400);
        assert_eq!(api.call("GET", "release?albumId=999", Value::Null).await.0, 404);
        // No indexer is set up, so there is nothing to answer from.
        assert_eq!(api.call("GET", &format!("release?albumId={id}"), Value::Null).await.0, 503);
        assert_eq!(api.call("POST", "release", json!({})).await.0, 400);
        assert_eq!(api.call("POST", "release", json!({ "guid": uuid::Uuid::new_v4(), "indexerId": 0 })).await.0, 404);
    }
}
