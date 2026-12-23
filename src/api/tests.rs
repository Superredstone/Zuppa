//! Requests go through the real router; every answer is checked against Lidarr's own API description.
use super::*;

pub(super) struct Api {
    base: String,
    key: String,
}

impl Api {
    pub async fn new(db: &PgPool) -> Self {
        let state = AppState { db: db.clone() };
        let app = routes(state.clone()).with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        crate::library::set_library_path(db, "/music").await.unwrap();
        Api { base, key: key(db).await.unwrap() }
    }

    async fn send(&self, method: &str, path: &str, key: Option<&str>, body: Value) -> (u16, Value) {
        let mut req = reqwest::Client::new().request(method.parse().unwrap(), format!("{}{path}", self.base));
        if let Some(k) = key {
            req = req.header("X-Api-Key", k);
        }
        if !body.is_null() {
            req = req.json(&body);
        }
        let res = req.send().await.unwrap();
        (res.status().as_u16(), serde_json::from_str(&res.text().await.unwrap()).unwrap_or(Value::Null))
    }

    pub async fn call(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        self.send(method, &format!("/api/v1/{path}"), Some(&self.key), body).await
    }

    /// GET that must succeed.
    pub async fn get(&self, path: &str) -> Value {
        let (status, body) = self.call("GET", path, Value::Null).await;
        assert_eq!(status, 200, "GET {path}: {body}");
        body
    }

    /// GET whose answer (or each of its items) must be a valid `schema`.
    pub async fn valid(&self, path: &str, schema: &str) -> Value {
        let v = self.get(path).await;
        match v.as_array() {
            Some(items) => items.iter().for_each(|i| assert_matches(schema, i)),
            None => assert_matches(schema, &v),
        }
        v
    }
}

/// (artist, album): one monitored official album of the artist `name`, its tracklist not fetched again.
pub(super) async fn album(db: &PgPool, name: &str, date: &str) -> (i64, i64) {
    let artist: i64 = sqlx::query_scalar("INSERT INTO artists (mbid, name, sort_name) VALUES ($1, $2, $2) RETURNING id")
        .bind(uuid::Uuid::new_v4())
        .bind(name)
        .fetch_one(db)
        .await
        .unwrap();
    (artist, album_of(db, artist, "Album", date).await)
}

pub(super) async fn album_of(db: &PgPool, artist: i64, title: &str, date: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO release_groups (mbid, artist_id, title, primary_type, first_release_date, monitored, tracks_fetched)
         VALUES ($1, $2, $3, 'Album', $4, true, true) RETURNING id",
    )
    .bind(uuid::Uuid::new_v4())
    .bind(artist)
    .bind(title)
    .bind(date)
    .fetch_one(db)
    .await
    .unwrap()
}

/// Checks a value against a schema of Lidarr's API: known fields only, right types, listed enum values.
#[track_caller]
pub(super) fn assert_matches(schema: &str, v: &Value) {
    static ALL: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| serde_json::from_str(include_str!("lidarr_schema.json")).unwrap());
    fn walk(s: &Value, v: &Value, at: &str) {
        if let Some(r) = s["$ref"].as_str() {
            let name = r.rsplit('/').next().unwrap();
            assert!(ALL[name].is_object(), "{name} is not in lidarr_schema.json");
            return walk(&ALL[name], v, at);
        }
        if v.is_null() {
            return assert_eq!(s["nullable"], true, "{at} can't be null");
        }
        if let Some(options) = s["enum"].as_array() {
            return assert!(options.contains(v), "{at}: {v} is not one of {options:?}");
        }
        match s["type"].as_str().unwrap_or_default() {
            "object" => {
                for (k, field) in v.as_object().unwrap_or_else(|| panic!("{at} must be an object: {v}")) {
                    let known = &s["properties"][k];
                    let field_schema = if known.is_null() { &s["additionalProperties"] } else { known };
                    assert!(field_schema.is_object(), "Lidarr has no {at}.{k}");
                    walk(field_schema, field, &format!("{at}.{k}"));
                }
            }
            "array" => v.as_array().unwrap_or_else(|| panic!("{at} must be a list: {v}")).iter().for_each(|i| walk(&s["items"], i, at)),
            "integer" if s["format"] == "int32" => assert!(v.as_i64().is_some_and(|n| i32::try_from(n).is_ok()), "{at} must be an int32: {v}"),
            "integer" => assert!(v.is_i64(), "{at} must be a whole number: {v}"),
            "number" => assert!(v.is_number(), "{at} must be a number: {v}"),
            "boolean" => assert!(v.is_boolean(), "{at} must be true or false: {v}"),
            "string" => {
                let text = v.as_str().unwrap_or_else(|| panic!("{at} must be text: {v}"));
                if s["format"] == "date-time" {
                    assert!(DateTime::parse_from_rfc3339(text).is_ok(), "{at} must be a date: {v}");
                }
            }
            other => panic!("{at}: unhandled schema type {other:?}"),
        }
    }
    assert!(v.is_object(), "{schema} must be an object: {v}");
    walk(&json!({ "$ref": schema }), v, schema);
}

#[test]
fn to_row_reads_prowlarr_fields() {
    let mut v = schema("Torznab");
    v["name"] = json!("Nyaa (Prowlarr)");
    v["fields"][0]["value"] = json!("http://prowlarr:9696/3/");
    v["fields"][2]["value"] = json!("k");
    assert_eq!(to_row(&v), Ok(("Nyaa (Prowlarr)".into(), "http://prowlarr:9696/3/api".into(), "k".into(), true)));
    assert!(to_row(&schema("Newznab")).is_err());
    let r = resource(7, &v.to_string(), &[2]);
    assert_eq!((r["id"].clone(), r["fields"][2]["value"].clone()), (json!(7), json!("********")));
    assert_eq!(r["tags"], json!([2]));
}

#[test]
fn bodies_are_read_as_lidarr_does() {
    let v = Body::parse(r#"{"Ids": [{"SubId": 1}], "Été": 2, "": 3}"#.as_bytes()).ok().unwrap();
    assert_eq!(v, json!({ "ids": [{ "subId": 1 }], "Été": 2, "": 3 }));
    assert!(Body::parse(b"[]").is_err() && Body::parse(b"").is_err() && Body::parse(b"{").is_err());
}

pub(super) fn a_root() -> Root {
    Root { id: 1, name: "Music".into(), path: "/music".into(), quality: 1, metadata: 1, monitor: "all".into(), monitor_new: true }
}

#[sqlx::test]
#[ignore = "needs DATABASE_URL"]
async fn refuses_unknown_folder_and_profile(db: PgPool) {
    crate::library::set_library_path(&db, "/music").await.unwrap();
    let ask = async |body: Value| picked(&db, &body).await.ok().map(|p| (p.root_folder, p.metadata_profile));
    let kept = (String::new(), String::new());
    for ok in [json!({}), json!({ "rootFolderPath": "" }), json!({ "qualityProfileId": 0, "metadataProfileId": null })] {
        assert_eq!(ask(ok.clone()).await, Some(kept.clone()), "{ok}");
    }
    assert_eq!(ask(json!({ "rootFolderPath": "/music/", "metadataProfileId": 1 })).await, Some(("1".into(), "1".into())));
    for wrong in [
        json!({ "rootFolderPath": "/other" }),
        json!({ "rootFolderPath": "/" }),
        json!({ "rootFolderPath": 3 }),
        json!({ "qualityProfileId": 999 }),
        json!({ "metadataProfileId": "1" }),
    ] {
        assert_eq!(ask(wrong.clone()).await, None, "{wrong}");
    }
}

#[sqlx::test]
#[ignore = "needs DATABASE_URL"]
async fn every_call_needs_the_key(db: PgPool) {
    let api = Api::new(&db).await;
    let (_, album) = album(&db, "A", "2019").await;
    let paths = ["system/status", "artist", "album", "track", "queue", "history", "command", "release", "indexer", "tag", "nothing-here"];
    for path in paths.iter().map(|p| p.to_string()).chain([format!("mediacover/album/{album}/cover.jpg")]) {
        for method in ["GET", "POST", "PUT", "DELETE"] {
            for key in [None, Some(""), Some("wrong")] {
                let (status, _) = api.send(method, &format!("/api/v1/{path}"), key, Value::Null).await;
                assert_eq!(status, 401, "{method} {path} with key {key:?}");
            }
        }
    }
    let url = |key: &str| format!("/api/v1/system/status?apikey={key}");
    assert_eq!(api.send("GET", &url(&api.key), None, Value::Null).await.0, 200);
    assert_eq!(api.send("GET", &url("wrong"), None, Value::Null).await.0, 401);
    assert_eq!(api.send("GET", "/ping", None, Value::Null).await, (200, json!({ "status": "OK" })));
}

#[sqlx::test]
#[ignore = "needs DATABASE_URL"]
async fn paths_ignore_case_and_final_slash_and_unknown_ones_are_json(db: PgPool) {
    let api = Api::new(&db).await;
    assert_eq!(api.get("rootFolder").await, api.get("rootfolder").await);
    assert_eq!(api.get("Tag/").await, json!([]));
    assert_eq!(api.call("POST", "tag/", json!({ "Label": "x" })).await.0, 201);
    assert_eq!(api.call("GET", "nothing-here", Value::Null).await, (404, json!({ "message": "NotFound" })));
}

/// Prowlarr sends an indexer, reads it back and removes it.
#[sqlx::test]
#[ignore = "needs DATABASE_URL"]
async fn prowlarr_sync(db: PgPool) {
    let api = Api::new(&db).await;
    let mut v = api.get("indexer/schema").await[1].clone();
    v["name"] = json!("Nyaa");
    v["fields"][0]["value"] = json!("http://prowlarr:9696/3/");
    v["fields"][2]["value"] = json!("secret");
    let (status, saved) = api.call("POST", "indexer", v).await;
    assert_eq!(status, 201);
    let path = format!("indexer/{}", saved["id"]);
    assert_eq!(api.get(&path).await["name"], "Nyaa");
    assert_eq!(saved["tags"], json!([]));

    // Tags set in Zuppa are reported, which is what makes Prowlarr keep them.
    let a = api.call("POST", "tag", json!({ "label": "a" })).await.1["id"].as_i64().unwrap();
    let b = api.call("POST", "tag", json!({ "label": "b" })).await.1["id"].as_i64().unwrap();
    let mut sent = saved.clone();
    sent["tags"] = json!([a]);
    assert_eq!(api.call("PUT", &path, sent.clone()).await.1["tags"], json!([a]));
    let id = saved["id"].as_i64().unwrap();
    crate::tags::set(&mut db.acquire().await.unwrap(), crate::tags::On::Indexer, id, &[b]).await.unwrap();
    let read = api.get(&path).await;
    assert_eq!((&read["tags"], &api.get("indexer").await[0]["tags"]), (&json!([b]), &json!([b])));
    assert_eq!(api.call("PUT", &path, read).await.1["tags"], json!([b]));
    // The hidden key that came with it stands for the saved one.
    let (key, stored): (String, String) = sqlx::query_as("SELECT api_key, prowlarr FROM indexers").fetch_one(&db).await.unwrap();
    assert!(key == "secret" && stored.contains("secret"), "{key} {stored}");
    sent.as_object_mut().unwrap().remove("tags");
    assert_eq!(api.call("PUT", &path, sent.clone()).await.1["tags"], json!([b]));
    sent["tags"] = json!([999]);
    assert_eq!(api.call("PUT", &path, sent.clone()).await.0, 400);
    sent["tags"] = json!([]);
    assert_eq!(api.call("PUT", &path, sent).await.1["tags"], json!([]));
    assert_eq!(api.call("DELETE", &path, Value::Null).await.0, 200);
    assert_eq!(api.get("indexer").await, json!([]));
}
