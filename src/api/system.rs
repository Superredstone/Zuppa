//! What Lidarr says about itself, its root folders, profiles and tags.
use super::*;
use crate::library;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/system/status", get(status))
        .route("/health", get(health))
        .route("/diskspace", get(disk_space))
        .route("/rootfolder", get(all_roots).post(add_root))
        .route("/rootfolder/{id}", get(one_root).put(edit_root).delete(delete_root))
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
                EXISTS (SELECT 1 FROM indexers WHERE enabled) OR EXISTS (SELECT 1 FROM download_clients WHERE enabled AND kind <> 'qbittorrent')",
    )
    .fetch_one(&s.db)
    .await?;
    let mut checks =
        vec![(clients, "DownloadClientCheck", "No download client is enabled".to_owned()), (sources, "IndexerSearchCheck", "No indexer is enabled".to_owned())];
    for r in root_folders::all(&s.db).await? {
        checks.push((tokio::fs::read_dir(&r.path).await.is_ok(), "RootFolderCheck", format!("The root folder can't be read: {}", r.path)));
    }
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
    let mut all = vec![];
    for r in root_folders::all(&s.db).await? {
        let (free, total) = disk(&r.path).await.unwrap_or_default();
        all.push(json!({ "id": r.id, "path": r.path, "label": r.name, "freeSpace": free, "totalSpace": total }));
    }
    Ok(Json(all).into_response())
}

// ---- Root folders: see `crate::root_folders` ----

/// All of them, or the one with this id.
async fn roots(db: &PgPool, id: Option<i64>) -> Result<Vec<Value>, Fail> {
    let mut all = vec![];
    for r in root_folders::all(db).await?.into_iter().filter(|r| id.is_none_or(|id| r.id == id)) {
        let tags: Vec<i64> =
            sqlx::query_scalar("SELECT tag_id FROM root_folder_tags WHERE root_folder_id = $1 ORDER BY tag_id").bind(r.id).fetch_all(db).await?;
        let disk = disk(&r.path).await;
        let (free, total) = disk.unwrap_or_default();
        all.push(json!({
            "id": r.id, "name": r.name, "path": r.path, "accessible": disk.is_some(), "freeSpace": free, "totalSpace": total,
            "defaultQualityProfileId": r.quality, "defaultMetadataProfileId": r.metadata, "defaultMonitorOption": r.monitor,
            "defaultNewItemMonitorOption": if r.monitor_new { "all" } else { "none" }, "defaultTags": tags,
        }));
    }
    Ok(all)
}

async fn all_roots(State(s): State<AppState>) -> Answer {
    Ok(Json(roots(&s.db, None).await?).into_response())
}

async fn one_root(State(s): State<AppState>, Path(id): Path<i64>) -> Answer {
    Ok(by_id(roots(&s.db, Some(id)).await?, id))
}

async fn add_root(State(s): State<AppState>, Body(body): Body) -> Answer {
    let id = save_root(&s.db, 0, &json!({}), &body).await?;
    Ok((StatusCode::CREATED, Json(roots(&s.db, Some(id)).await?.pop())).into_response())
}

async fn edit_root(State(s): State<AppState>, Path(id): Path<i64>, Body(body): Body) -> Answer {
    let Some(now) = roots(&s.db, Some(id)).await?.pop() else { return Ok(missing()) };
    if body["path"].as_str().is_some_and(|p| !p.is_empty() && now["path"].as_str().map(|n| n.trim_end_matches('/')) != Some(p.trim_end_matches('/'))) {
        return Ok(bad("Path", "The path of a root folder can't be changed; add another root folder"));
    }
    save_root(&s.db, id, &now, &body).await?;
    Ok((StatusCode::ACCEPTED, Json(roots(&s.db, Some(id)).await?.pop())).into_response())
}

/// Adds (id 0) or changes a root folder as the settings page does; what the body leaves out stays as in `now`.
async fn save_root(db: &PgPool, id: i64, now: &Value, body: &Value) -> Result<i64, Fail> {
    picked(db, &json!({ "qualityProfileId": body["defaultQualityProfileId"], "metadataProfileId": body["defaultMetadataProfileId"] })).await?;
    let tags = tag_ids(db, body, "defaultTags").await?.map_or_else(|| id_list(now, "defaultTags"), Ok)?;
    let stored: Option<(Option<i64>, Option<i64>)> =
        sqlx::query_as("SELECT quality_profile_id, metadata_profile_id FROM root_folders WHERE id = $1").bind(id).fetch_optional(db).await?;
    let (quality, metadata) = stored.unwrap_or_default();
    // Sent back as it was read, a folder that follows the default profile keeps following it.
    let profile = |key: &str, stored: Option<i64>| match body[key].as_i64() {
        Some(p) if p != 0 && now[key] != p => p.to_string(),
        _ => stored.map(|p| p.to_string()).unwrap_or_default(),
    };
    let text = |key: &str| body[key].as_str().or(now[key].as_str()).unwrap_or_default().to_owned();
    let names = ["all", "none", "new"];
    let new = choice(body, "defaultNewItemMonitorOption", &names)?.or(choice(now, "defaultNewItemMonitorOption", &names)?);
    let monitor = choice(body, "defaultMonitorOption", &super::artists::MONITOR)?.or(choice(now, "defaultMonitorOption", &super::artists::MONITOR)?);
    let mut form = vec![
        ("name", text("name")),
        ("path", if id == 0 { text("path") } else { now["path"].as_str().unwrap_or_default().to_owned() }),
        ("quality_profile", profile("defaultQualityProfileId", quality)),
        ("metadata_profile", profile("defaultMetadataProfileId", metadata)),
        ("monitor", monitor.unwrap_or("all").to_owned()),
    ];
    if new != Some("none") {
        form.push(("monitor_new", "true".into()));
    }
    form.extend(tags.iter().map(|t| ("tags", t.to_string())));
    let form: Vec<(String, String)> = form.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    Ok(root_folders::store(db, id, &form).await?)
}

/// Refused while artists use it; the music stays.
async fn delete_root(State(s): State<AppState>, Path(id): Path<i64>) -> Answer {
    if !root_folders::all(&s.db).await?.iter().any(|r| r.id == id) {
        return Ok(missing());
    }
    root_folders::remove(&s.db, id).await?;
    Ok(Json(json!({})).into_response())
}

// ---- Profiles ----

async fn qualities(db: &PgPool) -> Result<Vec<Value>, Fail> {
    let formats = crate::settings::all_formats(db).await?;
    let profiles = crate::settings::quality_profiles(db).await?;
    let show = |(id, name, allowed, until): (i64, String, Vec<i64>, Option<i64>)| {
        // Lidarr lists the best quality last.
        let mut items: Vec<_> = formats.iter().map(|f| (allowed.iter().position(|a| *a == f.id), f)).collect();
        items.sort_by_key(|(rank, _)| std::cmp::Reverse(rank.unwrap_or(usize::MAX)));
        let items: Vec<Value> =
            items.into_iter().map(|(rank, f)| json!({ "quality": { "id": f.id, "name": f.name }, "items": [], "allowed": rank.is_some() })).collect();
        json!({
            "id": id, "name": name, "upgradeAllowed": until.is_some(), "cutoff": until.or(allowed.last().copied()).unwrap_or(0), "items": items,
            "minFormatScore": 0, "cutoffFormatScore": 0, "formatItems": [],
        })
    };
    Ok(profiles.into_iter().map(show).collect())
}

async fn quality_profiles(State(s): State<AppState>) -> Answer {
    Ok(Json(qualities(&s.db).await?).into_response())
}

async fn quality_profile(State(s): State<AppState>, Path(id): Path<i64>) -> Answer {
    Ok(by_id(qualities(&s.db).await?, id))
}

async fn metadatas(db: &PgPool) -> Result<Vec<Value>, Fail> {
    let rows: Vec<(i64, String, Vec<String>, Vec<String>)> =
        sqlx::query_as("SELECT id, name, types, exclude FROM metadata_profiles ORDER BY id").fetch_all(db).await?;
    let has = |list: &[String], t: &str| list.iter().any(|x| x == t);
    let item = |i: usize, name: &str, allowed: bool| json!({ "id": i, "albumType": { "id": i, "name": name }, "allowed": allowed });
    let show = |(id, name, types, exclude): (i64, String, Vec<String>, Vec<String>)| {
        let primary: Vec<_> = library::TYPES.iter().enumerate().map(|(i, t)| item(i, t, has(&types, t))).collect();
        let secondary: Vec<_> = std::iter::once(item(0, "Studio", true))
            .chain(library::SECONDARY_TYPES.iter().enumerate().map(|(i, t)| item(i + 1, t, !has(&exclude, t))))
            .collect();
        let official = json!({ "id": 0, "releaseStatus": { "id": 0, "name": "Official" }, "allowed": true });
        json!({ "id": id, "name": name, "primaryAlbumTypes": primary, "secondaryAlbumTypes": secondary, "releaseStatuses": [official] })
    };
    Ok(rows.into_iter().map(show).collect())
}

async fn metadata_profiles(State(s): State<AppState>) -> Answer {
    Ok(Json(metadatas(&s.db).await?).into_response())
}

async fn metadata_profile(State(s): State<AppState>, Path(id): Path<i64>) -> Answer {
    Ok(by_id(metadatas(&s.db).await?, id))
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
        return Ok((StatusCode::CONFLICT, Json(json!({ "message": "An artist, indexer or root folder has this tag" }))).into_response());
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
        let all: i64 = sqlx::query_scalar("SELECT count(*) FROM quality_profiles").fetch_one(&db).await.unwrap();
        assert_eq!(profiles.as_array().unwrap().len() as i64, all);
        assert_eq!(api.valid(&format!("qualityprofile/{}", profiles[0]["id"]), "QualityProfileResource").await, profiles[0]);
        assert_eq!(api.call("GET", "qualityprofile/999", Value::Null).await.0, 404);
        let types = &api.valid("metadataprofile", "MetadataProfileResource").await[0]["primaryAlbumTypes"];
        assert_eq!(types[0], json!({ "id": 0, "albumType": { "id": 0, "name": "Album" }, "allowed": true }));
        api.valid("metadataprofile/1", "MetadataProfileResource").await;
        assert_eq!(api.call("GET", "metadataprofile/999", Value::Null).await.0, 404);
        // Nothing is set up, and /music doesn't exist.
        assert_eq!(api.valid("health", "HealthResource").await.as_array().unwrap().len(), 3);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn managing_root_folders(db: PgPool) {
        let api = Api::new(&db).await;
        let dir = std::env::temp_dir().join(format!("zuppa-api-root-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let tag = api.call("POST", "tag", json!({ "label": "x" })).await.1["id"].clone();
        let new = json!({ "name": "Two", "path": dir, "defaultMonitorOption": "none", "defaultNewItemMonitorOption": "none", "defaultTags": [tag] });
        let with = |key: &str, v: Value| {
            let mut new = new.clone();
            new[key] = v;
            new
        };
        for (key, wrong) in [
            ("name", json!("")),
            ("path", json!("/no/such/folder")),
            ("defaultQualityProfileId", json!(999)),
            ("defaultTags", json!([999])),
            ("defaultMonitorOption", json!("x")),
        ] {
            assert_eq!(api.call("POST", "rootfolder", with(key, wrong.clone())).await.0, 400, "{key}: {wrong}");
        }
        let (status, made) = api.call("POST", "rootfolder", new.clone()).await;
        assert_eq!(status, 201, "{made}");
        assert_matches("RootFolderResource", &made);
        assert_eq!((&made["path"], &made["defaultMonitorOption"], &made["defaultTags"]), (&json!(dir), &json!("none"), &json!([tag])));
        assert_eq!(api.call("POST", "rootfolder", new).await.0, 400, "the same folder twice");
        assert_eq!(api.valid("rootfolder", "RootFolderResource").await.as_array().unwrap().len(), 2);
        assert_eq!(api.valid("diskspace", "DiskSpaceResource").await.as_array().unwrap().len(), 2);

        // Sent back unchanged, nothing changes: it still follows the default profiles.
        let path = format!("rootfolder/{}", made["id"]);
        let same = |sent: &Value, got: &Value| ["id", "name", "path", "defaultMonitorOption", "defaultTags"].iter().all(|k| sent[k] == got[k]);
        let (status, saved) = api.call("PUT", &path, made.clone()).await;
        assert!(status == 202 && same(&made, &saved), "{saved}");
        let own: (Option<i64>, Option<i64>) =
            sqlx::query_as("SELECT quality_profile_id, metadata_profile_id FROM root_folders WHERE path = $1").bind(dir.to_str()).fetch_one(&db).await.unwrap();
        assert_eq!(own, (None, None));
        let saved = api.call("PUT", &path, json!({ "name": "Jazz", "defaultNewItemMonitorOption": "all" })).await.1;
        assert_eq!((&saved["name"], &saved["defaultNewItemMonitorOption"], &saved["defaultTags"]), (&json!("Jazz"), &json!("all"), &json!([tag])));
        assert_eq!(api.call("PUT", &path, json!({ "path": "/tmp" })).await.0, 400);
        assert_eq!(api.call("PUT", "rootfolder/1", json!({ "path": dir })).await.0, 400);

        let (artist, _) = album(&db, "A", "").await;
        sqlx::query("UPDATE artists SET root_folder_id = $2 WHERE id = $1").bind(artist).bind(made["id"].as_i64()).execute(&db).await.unwrap();
        assert_eq!(api.call("DELETE", &path, Value::Null).await.0, 400);
        sqlx::query("DELETE FROM artists").execute(&db).await.unwrap();
        assert_eq!(api.call("DELETE", &path, Value::Null).await.0, 200);
        assert_eq!(api.call("DELETE", &path, Value::Null).await.0, 404);
        assert_eq!(api.call("PUT", &path, json!({})).await.0, 404);
        assert_eq!(api.call("DELETE", "rootfolder/1", Value::Null).await.0, 400);
        std::fs::remove_dir(&dir).unwrap();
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
        sqlx::query("UPDATE tags SET color = '#3366cc'").execute(&db).await.unwrap();
        assert_eq!(api.call("PUT", &path, json!({ "label": "Metal" })).await.1["label"], "metal");
        let color: String = sqlx::query_scalar("SELECT color FROM tags").fetch_one(&db).await.unwrap();
        assert_eq!(color, "#3366cc");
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
