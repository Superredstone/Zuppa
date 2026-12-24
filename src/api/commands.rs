//! Lidarr's commands: refresh, scan and search, run in the background with a status to poll.
use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};

use super::*;
use crate::{downloads, jobs, library, wanted};

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/command", get(list).post(run)).route("/command/{id}", get(one))
}

struct Command {
    id: i64,
    name: &'static str,
    /// As it was sent, to tell equal ones.
    body: Value,
    /// One of Lidarr's CommandStatus.
    status: &'static str,
    message: String,
    queued: DateTime<Utc>,
    started: Option<DateTime<Utc>>,
    ended: Option<DateTime<Utc>>,
}

/// shortcut: in memory, so a restart forgets them; move to a table if programs need them longer.
static COMMANDS: Mutex<VecDeque<Command>> = Mutex::new(VecDeque::new());
const MAX: usize = 100;
/// Album searches wait for each other, to be gentle with indexers.
static SEARCHING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Between two albums, as in `downloads::search_wanted`.
const PAUSE: Duration = Duration::from_secs(10);

impl Command {
    fn resource(&self) -> Value {
        let result = match self.status {
            "completed" => "successful",
            "failed" => "unsuccessful",
            _ => "unknown",
        };
        json!({
            "id": self.id, "name": self.name, "commandName": self.name, "message": self.message, "body": { "name": self.name },
            "priority": "normal", "status": self.status, "result": result, "trigger": "manual",
            "queued": time(self.queued), "started": self.started.map(time), "ended": self.ended.map(time),
            "stateChangeTime": time(self.ended.or(self.started).unwrap_or(self.queued)), "sendUpdatesToClient": false, "updateScheduledTask": false,
        })
    }
}

/// What a command does.
enum Work {
    /// Artists; None for all of them.
    Refresh(Option<Vec<i64>>),
    Scan,
    Search(Vec<i64>),
    /// Everything missing or below the upgrade target.
    Wanted,
}

fn update(id: i64, change: impl FnOnce(&mut Command)) {
    if let Some(c) = COMMANDS.lock().unwrap().iter_mut().find(|c| c.id == id) {
        change(c);
    }
}

/// Queues a command, unless the same one is waiting or running. A running scan doesn't count: it may have
/// read the folder before the change this request is about.
fn start(db: PgPool, name: &'static str, body: Value, work: Work) -> Value {
    static NEXT: AtomicI64 = AtomicI64::new(1);
    let mut commands = COMMANDS.lock().unwrap();
    if let Some(same) =
        commands.iter().find(|c| c.name == name && c.body == body && if matches!(work, Work::Scan) { c.status == "queued" } else { c.ended.is_none() })
    {
        return same.resource();
    }
    // Running ones are never dropped, as programs still ask for them.
    while commands.len() >= MAX
        && let Some(old) = commands.iter().position(|c| c.ended.is_some())
    {
        commands.remove(old);
    }
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let command = Command { id, name, body, status: "queued", message: String::new(), queued: Utc::now(), started: None, ended: None };
    let shown = command.resource();
    commands.push_back(command);
    drop(commands);
    tokio::spawn(async move {
        let _turn = if matches!(work, Work::Search(_)) { Some(SEARCHING.lock().await) } else { None };
        update(id, |c| (c.status, c.started) = ("started", Some(Utc::now())));
        let done = work.run(&db, id).await;
        update(id, |c| {
            c.ended = Some(Utc::now());
            c.status = if done.is_ok() { "completed" } else { "failed" };
            if let Err(e) = done {
                tracing::warn!("{name}: {e:#}");
                // The error can hold an address with a key.
                c.message = "Failed; see Zuppa's logs".into();
            }
        });
    });
    shown
}

impl Work {
    /// Runs command `id`, which keeps the outcome of its last search.
    async fn run(self, db: &PgPool, id: i64) -> anyhow::Result<()> {
        let say = |m: String| update(id, |c| c.message = m);
        match self {
            Work::Refresh(artists) => {
                let ids = match artists {
                    Some(ids) => ids,
                    None => sqlx::query_scalar("SELECT id FROM artists WHERE NOT custom ORDER BY id").fetch_all(db).await?,
                };
                let mut failed = 0;
                for (i, artist) in ids.iter().enumerate() {
                    if i > 0 {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    if let Err(e) = library::refresh_one(db, *artist).await {
                        tracing::warn!("refreshing artist {artist}: {e:#}");
                        failed += 1;
                    }
                }
                anyhow::ensure!(failed == 0, "{failed} of {} artists failed", ids.len());
            }
            Work::Scan => {
                jobs::enqueue_once(db, "library_scan", Value::Null).await?;
                while jobs::is_active(db, "library_scan").await? {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                let last: Option<String> =
                    sqlx::query_scalar("SELECT status FROM jobs WHERE kind = 'library_scan' ORDER BY id DESC LIMIT 1").fetch_optional(db).await?;
                anyhow::ensure!(last.as_deref() != Some("failed"), "The library scan failed");
            }
            Work::Search(albums) => {
                let mut failed = 0;
                for (i, album) in albums.iter().enumerate() {
                    if i > 0 {
                        tokio::time::sleep(PAUSE).await;
                    }
                    match downloads::search_album_now(db, *album).await {
                        Ok(note) => say(note),
                        Err(e) => {
                            tracing::warn!("searching album {album}: {e:#}");
                            failed += 1;
                        }
                    }
                }
                anyhow::ensure!(failed == 0, "{failed} of {} searches failed", albums.len());
            }
            Work::Wanted => {
                if downloads::PROGRESS.lock().unwrap().is_some() {
                    say("A search is already running".into());
                    return Ok(());
                }
                downloads::search_wanted(db, true, None, None).await?;
            }
        }
        Ok(())
    }
}

/// The artist's monitored, released albums without files.
pub(super) async fn missing_albums(db: &PgPool, artist: i64) -> sqlx::Result<Vec<i64>> {
    sqlx::query_scalar(
        "SELECT id FROM release_groups r WHERE artist_id = $1 AND monitored AND first_release_date <> '' AND first_release_date <= to_char(now(), 'YYYY-MM-DD')
           AND NOT EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id) ORDER BY id",
    )
    .bind(artist)
    .fetch_all(db)
    .await
}

/// The artist's monitored albums below the upgrade target.
async fn upgradable_albums(db: &PgPool, artist: i64) -> anyhow::Result<Vec<i64>> {
    Ok(sqlx::query_scalar("SELECT id FROM release_groups WHERE artist_id = $1 AND id = ANY($2) ORDER BY id")
        .bind(artist)
        .bind(wanted::upgrade_ids(db, true).await?)
        .fetch_all(db)
        .await?)
}

async fn searchable_albums(db: &PgPool, artist: i64) -> anyhow::Result<Vec<i64>> {
    Ok([missing_albums(db, artist).await?, upgradable_albums(db, artist).await?].concat())
}

/// Searches these albums in the background, as an AlbumSearch command.
pub(super) fn search(db: PgPool, albums: Vec<i64>) {
    if !albums.is_empty() {
        start(db, "AlbumSearch", json!({ "albumIds": albums }), Work::Search(albums));
    }
}

async fn run(State(s): State<AppState>, Body(body): Body) -> Answer {
    let db = &s.db;
    // Read strictly: an unread artist would turn into all of them.
    let id = |key: &str| match &body[key] {
        Value::Null => Ok(None),
        v => v.as_i64().map(Some).ok_or_else(|| Fail(bad(key, "Must be a number"))),
    };
    let artist = id("artistId")?;
    let needed = |key: &str| Fail(bad(key, format!("{key} is required")));
    let (name, work) = match body["name"].as_str().unwrap_or_default().to_ascii_lowercase().as_str() {
        "refreshartist" => {
            let artists: Vec<i64> = id_list(&body, "artistIds")?.into_iter().chain(artist).collect();
            ("RefreshArtist", Work::Refresh(Some(artists).filter(|a| !a.is_empty())))
        }
        "refreshalbum" => {
            let album = id("albumId")?.ok_or_else(|| needed("albumId"))?;
            let artist: Option<i64> = sqlx::query_scalar("SELECT artist_id FROM release_groups WHERE id = $1").bind(album).fetch_optional(db).await?;
            ("RefreshAlbum", Work::Refresh(Some(vec![artist.ok_or_else(|| Fail(bad("albumId", "No such album")))?])))
        }
        "rescanfolders" => ("RescanFolders", Work::Scan),
        "rescanartist" => ("RescanArtist", Work::Scan),
        "artistsearch" => ("ArtistSearch", Work::Search(searchable_albums(db, artist.ok_or_else(|| needed("artistId"))?).await?)),
        "albumsearch" => match id_list(&body, "albumIds")? {
            ids if ids.is_empty() => return Err(needed("albumIds")),
            ids => ("AlbumSearch", Work::Search(ids)),
        },
        "missingalbumsearch" => match artist {
            Some(a) => ("MissingAlbumSearch", Work::Search(missing_albums(db, a).await?)),
            None => ("MissingAlbumSearch", Work::Wanted),
        },
        "cutoffunmetalbumsearch" => match artist {
            Some(a) => ("CutoffUnmetAlbumSearch", Work::Search(upgradable_albums(db, a).await?)),
            None => ("CutoffUnmetAlbumSearch", Work::Wanted),
        },
        _ => return Ok(bad("name", "Zuppa doesn't have this command")),
    };
    Ok((StatusCode::CREATED, Json(start(s.db.clone(), name, body.clone(), work))).into_response())
}

async fn list() -> Json<Vec<Value>> {
    Json(COMMANDS.lock().unwrap().iter().map(Command::resource).collect())
}

async fn one(Path(id): Path<i64>) -> Response {
    COMMANDS.lock().unwrap().iter().find(|c| c.id == id).map_or_else(missing, |c| Json(c.resource()).into_response())
}

#[cfg(test)]
mod tests {
    use super::{super::tests::*, *};

    /// Waits for the command to end.
    async fn ended(api: &Api, id: &Value) -> Value {
        for _ in 0..100 {
            let c = api.valid(&format!("command/{id}"), "CommandResource").await;
            if c["status"] == "completed" || c["status"] == "failed" {
                return c;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("command {id} never ended");
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn same_queued_command_runs_once(db: PgPool) {
        let api = Api::new(&db).await;
        let (_, id) = album(&db, "A", "2019").await;
        // Something to say without going online: the album is downloading already.
        sqlx::query("INSERT INTO downloads (release_group_id, title) VALUES ($1, 'A')").bind(id).execute(&db).await.unwrap();
        let body = json!({ "name": "albumsearch", "albumIds": [id], "marker": db.connect_options().get_database() });
        let busy = SEARCHING.lock().await;
        let (status, first) = api.call("POST", "command", body.clone()).await;
        assert_eq!((status, &first["name"], &first["status"]), (201, &json!("AlbumSearch"), &json!("queued")));
        assert_eq!(api.call("POST", "command", body.clone()).await.1["id"], first["id"]);
        drop(busy);
        let done = ended(&api, &first["id"]).await;
        assert_eq!((&done["status"], &done["result"]), (&json!("completed"), &json!("successful")));
        assert!(done["message"].as_str().unwrap().starts_with("Already downloading"), "{done}");
        assert_ne!(api.call("POST", "command", body).await.1["id"], first["id"], "one that ended can run again");
        assert!(api.valid("command", "CommandResource").await.as_array().unwrap().iter().any(|c| c["id"] == first["id"]));
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn wrong_commands(db: PgPool) {
        let api = Api::new(&db).await;
        for wrong in
            [json!({}), json!({ "name": "Backup" }), json!({ "name": "AlbumSearch" }), json!({ "name": "ArtistSearch" }), json!({ "name": "RefreshAlbum" })]
        {
            assert_eq!(api.call("POST", "command", wrong.clone()).await.0, 400, "{wrong}");
        }
        assert_eq!(api.call("GET", "command/999999999", Value::Null).await.0, 404);
        let (_, c) = api.call("POST", "command", json!({ "name": "RefreshArtist", "artistId": 999 })).await;
        let failed = ended(&api, &c["id"]).await;
        assert_eq!((&failed["status"], &failed["result"]), (&json!("failed"), &json!("unsuccessful")));
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn rescan_queues_one_scan(db: PgPool) {
        let api = Api::new(&db).await;
        let (_, c) = api.call("POST", "command", json!({ "name": "RescanFolders", "marker": db.connect_options().get_database() })).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(api.get(&format!("command/{}", c["id"])).await["status"], "started");
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM jobs WHERE kind = 'library_scan'").fetch_one(&db).await.unwrap(), 1);
        sqlx::query("UPDATE jobs SET status = 'done'").execute(&db).await.unwrap();
        assert_eq!(ended(&api, &c["id"]).await["result"], "successful");
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn artist_search_takes_missing_and_upgradable_albums(db: PgPool) {
        let (artist, missing) = album(&db, "A", "2019").await;
        let upgradable = album_of(&db, artist, "B", "2020").await;
        let good = album_of(&db, artist, "C", "2021").await;
        album_of(&db, artist, "Future", "2999").await;
        let (_, other) = album(&db, "Other", "2019").await;
        sqlx::query("UPDATE quality_profiles SET upgrade_until = (SELECT id FROM formats WHERE name = 'FLAC')").execute(&db).await.unwrap();
        for (id, format) in [(upgradable, "mp3"), (good, "flac"), (other, "mp3")] {
            sqlx::query("INSERT INTO files (path, size, format, bitrate, release_group_id, match_confidence) VALUES ($1::bigint::text, 1, $2, 320, $1, 1.0)")
                .bind(id)
                .bind(format)
                .execute(&db)
                .await
                .unwrap();
        }
        assert_eq!(searchable_albums(&db, artist).await.unwrap(), [missing, upgradable]);
    }

    /// A running refresh takes in a repeated request; a scan doesn't, as it may have read the folder already.
    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn running_commands_are_not_repeated(db: PgPool) {
        let marker = json!(db.connect_options().get_database());
        let begin = |name, work| start(db.clone(), name, json!({ "marker": marker }), work)["id"].clone();
        let refresh = || Work::Refresh(Some(vec![998, 999]));
        let first = begin("RefreshArtist", refresh());
        // It pauses a second between its two artists.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(begin("RefreshArtist", refresh()), first);
        let scan = begin("RescanFolders", Work::Scan);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_ne!(begin("RescanFolders", Work::Scan), scan);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn searches_stay_with_the_artist(db: PgPool) {
        let api = Api::new(&db).await;
        let (artist, mine) = album(&db, "A", "2019").await;
        let (_, other) = album(&db, "Other", "2019").await;
        // Nothing goes online: both are downloading already.
        sqlx::query("INSERT INTO downloads (release_group_id, title) VALUES ($1, 'A'), ($2, 'B')").bind(mine).bind(other).execute(&db).await.unwrap();
        for (name, message) in [("MissingAlbumSearch", "Already downloading"), ("CutoffUnmetAlbumSearch", "")] {
            let body = json!({ "name": name, "artistId": artist, "marker": db.connect_options().get_database() });
            let (_, c) = api.call("POST", "command", body).await;
            let done = ended(&api, &c["id"]).await;
            assert_eq!(done["status"], "completed");
            assert!(done["message"].as_str().unwrap().starts_with(message) && (message.is_empty() == (done["message"] == "")), "{done}");
        }
        for wrong in ["RefreshArtist", "ArtistSearch", "MissingAlbumSearch"] {
            assert_eq!(api.call("POST", "command", json!({ "name": wrong, "artistId": "5" })).await.0, 400, "{wrong}");
        }
        assert_eq!(api.call("POST", "command", json!({ "name": "RefreshAlbum", "albumId": "5" })).await.0, 400);
    }
}
