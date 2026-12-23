//! What Lidarr says about itself, its folder, profiles and tags.
use super::*;
use crate::library;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/system/status", get(status))
        .route("/health", get(health))
        .route("/diskspace", get(disk_space))
        .route("/rootfolder", get(root_folders))
        .route("/rootfolder/{id}", get(root_folder))
        .route("/qualityprofile", get(quality_profiles))
        .route("/qualityprofile/{id}", get(quality_profile))
        .route("/metadataprofile", get(metadata_profiles))
        .route("/metadataprofile/{id}", get(metadata_profile))
        .route("/tag", get(tags).post(add_tag))
        .route("/tag/{id}", get(tag).put(rename_tag).delete(delete_tag))
        .route("/tag/detail", get(tag_details))
        .route("/tag/detail/{id}", get(tag_detail))
}

/// Some programs check that the app is Lidarr.
async fn status() -> Json<Value> {
    Json(json!({
        "appName": "Lidarr", "instanceName": "Zuppa", "version": VERSION, "packageVersion": env!("CARGO_PKG_VERSION"),
        "isProduction": true, "isDebug": false, "isLinux": true, "isDocker": true, "osName": "linux", "mode": "console",
        "branch": "master", "databaseType": "postgreSQL", "authentication": "external", "urlBase": "",
    }))
}

async fn health(State(s): State<AppState>) -> Answer {
    let (clients, sources): (bool, bool) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM download_clients WHERE enabled),
                EXISTS (SELECT 1 FROM indexers WHERE enabled) OR EXISTS (SELECT 1 FROM download_clients WHERE enabled AND kind = 'slskd')",
    )
    .fetch_one(&s.db)
    .await?;
    let root = library_path(&s.db).await?;
    let readable = tokio::fs::read_dir(&root).await.is_ok();
    let checks = [
        (clients, "DownloadClientCheck", "No download client is enabled".to_owned()),
        (sources, "IndexerSearchCheck", "No indexer is enabled".to_owned()),
        (readable, "RootFolderCheck", format!("The music folder can't be read: {root}")),
    ];
    let problems: Vec<Value> = checks
        .into_iter()
        .filter(|(ok, ..)| !ok)
        .enumerate()
        .map(|(i, (_, source, message))| json!({ "id": i + 1, "source": source, "type": "warning", "message": message }))
        .collect();
    Ok(Json(problems).into_response())
}

/// (free, total) bytes of the disk holding `path`; None when it can't be read. The standard library can't tell.
async fn disk(path: &str) -> Option<(i64, i64)> {
    let out = tokio::process::Command::new("df").args(["-B1", "--output=avail,size", "--", path]).output().await.ok().filter(|o| o.status.success())?;
    let text = String::from_utf8(out.stdout).ok()?;
    let mut numbers = text.lines().nth(1)?.split_whitespace().map(|n| n.parse().ok());
    Some((numbers.next()??, numbers.next()??))
}

async fn disk_space(State(s): State<AppState>) -> Answer {
    let path = library_path(&s.db).await?;
    let (free, total) = disk(&path).await.unwrap_or_default();
    Ok(Json(json!([{ "id": ONLY, "path": path, "label": "", "freeSpace": free, "totalSpace": total }])).into_response())
}

async fn root(db: &PgPool) -> Result<Value, Fail> {
    let fixed = Fixed::load(db).await?;
    let disk = disk(&fixed.root).await;
    let (free, total) = disk.unwrap_or_default();
    Ok(json!({
        "id": ONLY, "name": "Music", "path": fixed.root, "accessible": disk.is_some(), "freeSpace": free, "totalSpace": total,
        "defaultQualityProfileId": fixed.quality, "defaultMetadataProfileId": ONLY,
        "defaultMonitorOption": "all", "defaultNewItemMonitorOption": "all", "defaultTags": [],
    }))
}

async fn root_folders(State(s): State<AppState>) -> Answer {
    Ok(Json([root(&s.db).await?]).into_response())
}

async fn root_folder(State(s): State<AppState>, Path(id): Path<i64>) -> Answer {
    Ok(if id == ONLY { Json(root(&s.db).await?).into_response() } else { missing() })
}

/// The default profile; None on an install without any.
async fn quality(db: &PgPool) -> Result<Option<Value>, Fail> {
    let Some((id, name, allowed, until)) = crate::settings::default_profile(db).await? else { return Ok(None) };
    let formats = crate::settings::default_quality(db).await?.formats;
    // Lidarr lists the best quality last.
    let mut items: Vec<_> = formats.iter().map(|f| (allowed.iter().position(|a| *a == f.id), f)).collect();
    items.sort_by_key(|(rank, _)| std::cmp::Reverse(rank.unwrap_or(usize::MAX)));
    let items: Vec<Value> =
        items.into_iter().map(|(rank, f)| json!({ "quality": { "id": f.id, "name": f.name }, "items": [], "allowed": rank.is_some() })).collect();
    Ok(Some(json!({
        "id": id, "name": name, "upgradeAllowed": until.is_some(), "cutoff": until.or(allowed.last().copied()).unwrap_or(0), "items": items,
        "minFormatScore": 0, "cutoffFormatScore": 0, "formatItems": [],
    })))
}

async fn quality_profiles(State(s): State<AppState>) -> Answer {
    Ok(Json(quality(&s.db).await?.into_iter().collect::<Vec<_>>()).into_response())
}

async fn quality_profile(State(s): State<AppState>, Path(id): Path<i64>) -> Answer {
    Ok(quality(&s.db).await?.filter(|p| p["id"] == id).map_or_else(missing, |p| Json(p).into_response()))
}

/// The album types monitored by default, as Lidarr's one metadata profile.
async fn metadata(db: &PgPool) -> Result<Value, Fail> {
    let (types, exclude): (Vec<String>, Vec<String>) =
        sqlx::query_as("SELECT types, exclude FROM metadata_profiles WHERE id = default_metadata_profile()").fetch_one(db).await?;
    let has = |list: &[String], t: &str| list.iter().any(|x| x == t);
    let item = |i: usize, name: &str, allowed: bool| json!({ "id": i, "albumType": { "id": i, "name": name }, "allowed": allowed });
    let primary: Vec<_> = library::TYPES.iter().enumerate().map(|(i, t)| item(i, t, has(&types, t))).collect();
    let secondary: Vec<_> =
        std::iter::once(item(0, "Studio", true)).chain(library::SECONDARY_TYPES.iter().enumerate().map(|(i, t)| item(i + 1, t, !has(&exclude, t)))).collect();
    let official = json!({ "id": 0, "releaseStatus": { "id": 0, "name": "Official" }, "allowed": true });
    Ok(json!({ "id": ONLY, "name": "Standard", "primaryAlbumTypes": primary, "secondaryAlbumTypes": secondary, "releaseStatuses": [official] }))
}

async fn metadata_profiles(State(s): State<AppState>) -> Answer {
    Ok(Json([metadata(&s.db).await?]).into_response())
}

async fn metadata_profile(State(s): State<AppState>, Path(id): Path<i64>) -> Answer {
    Ok(if id == ONLY { Json(metadata(&s.db).await?).into_response() } else { missing() })
}

// ---- Tags: see `crate::tags` ----

async fn all_tags(db: &PgPool) -> Result<Vec<Value>, Fail> {
    let rows: Vec<(i64, String)> = sqlx::query_as("SELECT id, label FROM tags ORDER BY label").fetch_all(db).await?;
    Ok(rows.into_iter().map(|(id, label)| json!({ "id": id, "label": label })).collect())
}

async fn tags(State(s): State<AppState>) -> Answer {
    Ok(Json(all_tags(&s.db).await?).into_response())
}

fn by_id(all: Vec<Value>, id: i64) -> Response {
    all.into_iter().find(|v| v["id"] == id).map_or_else(missing, |v| Json(v).into_response())
}

async fn tag(State(s): State<AppState>, Path(id): Path<i64>) -> Answer {
    Ok(by_id(all_tags(&s.db).await?, id))
}

fn label(body: &Value) -> Result<String, Fail> {
    let label = body["label"].as_str().unwrap_or_default().trim().to_lowercase();
    if label.is_empty() { Err(Fail(bad("Label", "A tag needs a label"))) } else { Ok(label) }
}

/// Adds a tag; one that is already there is returned, as Lidarr does.
async fn add_tag(State(s): State<AppState>, Body(body): Body) -> Answer {
    let label = label(&body)?;
    let id: i64 = sqlx::query_scalar("INSERT INTO tags (label) VALUES ($1) ON CONFLICT (label) DO UPDATE SET label = $1 RETURNING id")
        .bind(&label)
        .fetch_one(&s.db)
        .await?;
    Ok((StatusCode::CREATED, Json(json!({ "id": id, "label": label }))).into_response())
}

async fn rename_tag(State(s): State<AppState>, Path(id): Path<i64>, Body(body): Body) -> Answer {
    let label = label(&body)?;
    match crate::tags::rename(&s.db, id, &label).await {
        Ok(false) => Ok(missing()),
        Ok(true) => Ok((StatusCode::ACCEPTED, Json(json!({ "id": id, "label": label }))).into_response()),
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => Ok(bad("Label", "Another tag has this label")),
        Err(e) => Err(e.into()),
    }
}

async fn delete_tag(State(s): State<AppState>, Path(id): Path<i64>) -> Answer {
    if crate::tags::used(&s.db, id).await? {
        return Ok((StatusCode::CONFLICT, Json(json!({ "message": "An artist or indexer has this tag" }))).into_response());
    }
    let done = sqlx::query("DELETE FROM tags WHERE id = $1").bind(id).execute(&s.db).await?;
    Ok(if done.rows_affected() == 0 { missing() } else { Json(json!({})).into_response() })
}

async fn details(db: &PgPool) -> Result<Vec<Value>, Fail> {
    let rows: Vec<(i64, String, Vec<i64>, Vec<i64>)> = sqlx::query_as(
        "SELECT id, label, ARRAY(SELECT artist_id FROM artist_tags WHERE tag_id = t.id ORDER BY artist_id),
                ARRAY(SELECT indexer_id FROM indexer_tags WHERE tag_id = t.id ORDER BY indexer_id)
         FROM tags t ORDER BY label",
    )
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, label, artists, indexers)| {
            json!({ "id": id, "label": label, "artistIds": artists, "delayProfileIds": [], "importListIds": [], "notificationIds": [],
                    "restrictionIds": [], "indexerIds": indexers, "downloadClientIds": [], "autoTagIds": [] })
        })
        .collect())
}

async fn tag_details(State(s): State<AppState>) -> Answer {
    Ok(Json(details(&s.db).await?).into_response())
}

async fn tag_detail(State(s): State<AppState>, Path(id): Path<i64>) -> Answer {
    Ok(by_id(details(&s.db).await?, id))
}

#[cfg(test)]
mod tests {
    use super::{super::tests::*, *};

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn answers_match_lidarr(db: PgPool) {
        let api = Api::new(&db).await;
        assert_eq!(api.valid("system/status", "SystemResource").await["appName"], "Lidarr");
        assert_eq!(api.valid("rootfolder", "RootFolderResource").await[0]["path"], "/music");
        api.valid("rootfolder/1", "RootFolderResource").await;
        api.valid("diskspace", "DiskSpaceResource").await;
        let profiles = api.valid("qualityprofile", "QualityProfileResource").await;
        assert_eq!(profiles.as_array().unwrap().len(), 1);
        assert_eq!(api.valid(&format!("qualityprofile/{}", profiles[0]["id"]), "QualityProfileResource").await, profiles[0]);
        assert_eq!(api.call("GET", "qualityprofile/999", Value::Null).await.0, 404);
        let types = &api.valid("metadataprofile", "MetadataProfileResource").await[0]["primaryAlbumTypes"];
        assert_eq!(types[0], json!({ "id": 0, "albumType": { "id": 0, "name": "Album" }, "allowed": true }));
        api.valid("metadataprofile/1", "MetadataProfileResource").await;
        // Nothing is set up, and /music doesn't exist.
        assert_eq!(api.valid("health", "HealthResource").await.as_array().unwrap().len(), 3);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn tags(db: PgPool) {
        let api = Api::new(&db).await;
        let (status, tag) = api.call("POST", "tag", json!({ "label": " Rock " })).await;
        assert_eq!((status, &tag["label"]), (201, &json!("rock")));
        assert_eq!(api.call("POST", "tag", json!({ "label": "rock" })).await.1["id"], tag["id"]);
        assert_eq!(api.call("POST", "tag", json!({ "label": " " })).await.0, 400);
        let path = format!("tag/{}", tag["id"]);
        assert_eq!(api.call("PUT", &path, json!({ "label": "Metal" })).await.1["label"], "metal");
        let (artist, _) = album(&db, "A", "").await;
        sqlx::query("INSERT INTO artist_tags VALUES ($1, $2)").bind(artist).bind(tag["id"].as_i64()).execute(&db).await.unwrap();
        assert_eq!(api.valid("tag/detail", "TagDetailsResource").await[0]["artistIds"], json!([artist]));
        assert_eq!(api.call("DELETE", &path, Value::Null).await.0, 409);
        sqlx::query("DELETE FROM artists").execute(&db).await.unwrap();
        let indexer: i64 = sqlx::query_scalar("INSERT INTO indexers (name, url) VALUES ('I', 'x') RETURNING id").fetch_one(&db).await.unwrap();
        crate::tags::set(&mut db.acquire().await.unwrap(), crate::tags::On::Indexer, indexer, &[tag["id"].as_i64().unwrap()]).await.unwrap();
        let detail = api.valid("tag/detail", "TagDetailsResource").await;
        assert_eq!((&detail[0]["artistIds"], &detail[0]["indexerIds"]), (&json!([]), &json!([indexer])));
        assert_eq!(api.call("DELETE", &path, Value::Null).await.0, 409);
        sqlx::query("DELETE FROM indexers").execute(&db).await.unwrap();
        assert_eq!(api.call("DELETE", &path, Value::Null).await.0, 200);
        assert_eq!(api.valid("tag", "TagResource").await, json!([]));
        assert_eq!(api.call("GET", &path, Value::Null).await.0, 404);
    }
}
