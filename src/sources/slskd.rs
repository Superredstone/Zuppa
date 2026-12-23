//! Minimal slskd (Soulseek) API v0 client: search, enqueue a folder, list transfers.
use anyhow::{Context, bail};
use serde::Deserialize;
use serde_json::json;
use std::{collections::HashMap, time::Duration};

use super::{qbittorrent::Torrent, torznab::Release};

pub struct Slskd {
    http: reqwest::Client,
    url: String,
    /// "Bearer <token>" from a login, or an API key sent as X-API-Key.
    auth: (&'static str, String),
    client_id: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct File {
    filename: String,
    size: i64,
    bit_rate: Option<i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Response {
    username: String,
    files: Vec<File>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Transfer {
    id: String,
    filename: String,
    size: i64,
    state: String,
    bytes_transferred: i64,
    average_speed: f64,
}

#[derive(Deserialize)]
struct UserTransfers {
    username: String,
    directories: Vec<TransferDir>,
}

#[derive(Deserialize)]
struct TransferDir {
    files: Vec<Transfer>,
}

/// `slskd:<client id>:<username length>:<username><folder>`, the link of a search result.
pub fn link(client_id: i64, username: &str, dir: &str) -> String {
    format!("slskd:{client_id}:{}:{username}{dir}", username.len())
}

/// (client id, username, folder) from `link`.
pub fn parse_link(link: &str) -> Option<(i64, &str, &str)> {
    let mut parts = link.strip_prefix("slskd:")?.splitn(3, ':');
    let client = parts.next()?.parse().ok()?;
    let len: usize = parts.next()?.parse().ok()?;
    let rest = parts.next()?;
    Some((client, rest.get(..len)?, rest.get(len..)?))
}

/// Soulseek paths use backslashes; the folder is everything before the last one.
fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('\\').unwrap_or(("", path))
}

impl Slskd {
    /// With a username, logs in for a token; with only a password, uses it as an API key.
    pub async fn login(client_id: i64, url: &str, username: &str, password: &str) -> anyhow::Result<Self> {
        let url = url.trim().trim_end_matches('/').to_owned();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            bail!("The URL must start with http:// or https://");
        }
        let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build()?;
        let auth = if username.is_empty() {
            ("X-API-Key", password.to_owned())
        } else {
            #[derive(Deserialize)]
            struct Session {
                token: String,
            }
            let res = http
                .post(format!("{url}/api/v0/session"))
                .json(&json!({ "username": username, "password": password }))
                .send()
                .await
                .with_context(|| format!("Could not reach slskd at {}", super::shown(&url)))?;
            match res.status().as_u16() {
                200 => ("Authorization", format!("Bearer {}", res.json::<Session>().await?.token)),
                401 => bail!("slskd rejected the username or password"),
                code => bail!("slskd answered HTTP {code}. Is this the web UI address?"),
            }
        };
        Ok(Self { http, url, auth, client_id })
    }

    fn req(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http.request(method, format!("{}/api/v0/{path}", self.url)).header(self.auth.0, &self.auth.1)
    }

    async fn get<T: for<'de> Deserialize<'de>>(&self, path: &str) -> anyhow::Result<T> {
        let res = self.req(reqwest::Method::GET, path).send().await?;
        if res.status() == 401 {
            bail!("slskd rejected the API key");
        }
        Ok(res.error_for_status()?.json().await?)
    }

    pub async fn version(&self) -> anyhow::Result<String> {
        self.get("application/version").await
    }

    /// Searches Soulseek and returns one result per user folder holding audio files.
    pub async fn search(&self, query: &str, label: &str) -> anyhow::Result<Vec<Release>> {
        let id = uuid::Uuid::new_v4();
        let r = self.req(reqwest::Method::POST, "searches").json(&json!({ "id": id, "searchText": query })).send().await?;
        // slskd answers 409 when it is not logged in to the Soulseek server.
        anyhow::ensure!(
            r.status() != reqwest::StatusCode::CONFLICT,
            "slskd is not connected to Soulseek; check its Soulseek username and password"
        );
        r.error_for_status()?;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct State {
            is_complete: bool,
        }
        // slskd stops a search after its own timeout (15s by default); stop waiting a bit after.
        for _ in 0..25 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if self.get::<State>(&format!("searches/{id}")).await?.is_complete {
                break;
            }
        }
        let responses: Vec<Response> = self.get(&format!("searches/{id}/responses")).await?;
        let _ = self.req(reqwest::Method::DELETE, &format!("searches/{id}")).send().await;
        Ok(folders(self.client_id, label, responses))
    }

    /// Enqueues every audio file of the result's folder; slskd saves them under its downloads folder.
    pub async fn add(&self, link: &str) -> anyhow::Result<()> {
        let (_, username, dir) = parse_link(link).context("not a slskd result")?;
        #[derive(Deserialize)]
        struct Dir {
            files: Vec<File>,
        }
        let user = urlencode(username);
        let listed: Vec<Dir> = self
            .req(reqwest::Method::POST, &format!("users/{user}/directory"))
            .json(&json!({ "directory": dir }))
            .send()
            .await?
            .error_for_status()
            .with_context(|| format!("{username} did not list the folder; they may be offline"))?
            .json()
            .await?;
        let files: Vec<_> = listed
            .into_iter()
            .flat_map(|d| d.files)
            .filter(|f| is_audio(&f.filename))
            .map(|f| json!({ "filename": format!("{dir}\\{}", f.filename), "size": f.size }))
            .collect();
        anyhow::ensure!(!files.is_empty(), "{username} has no audio files in that folder anymore");
        self.req(reqwest::Method::POST, &format!("transfers/downloads/{user}"))
            .json(&files)
            .send()
            .await?
            .error_for_status()
            .context("slskd refused the download")?;
        Ok(())
    }

    /// Zuppa's downloads on this client, one item per folder, as `Torrent`s so the Downloads page and
    /// importer treat them like torrents. `wanted` maps (username, folder) to the `downloads` row id.
    pub async fn items(&self, wanted: &HashMap<(String, String), i64>) -> anyhow::Result<Vec<Torrent>> {
        let downloads_dir: String = {
            #[derive(Deserialize)]
            struct Dirs {
                downloads: String,
            }
            #[derive(Deserialize)]
            struct Options {
                directories: Dirs,
            }
            self.get::<Options>("options").await?.directories.downloads
        };
        let mut groups: HashMap<(String, String), Vec<Transfer>> = HashMap::new();
        for user in self.get::<Vec<UserTransfers>>("transfers/downloads").await? {
            for t in user.directories.into_iter().flat_map(|d| d.files) {
                let dir = split(&t.filename).0.to_owned();
                groups.entry((user.username.clone(), dir)).or_default().push(t);
            }
        }
        let mut items = Vec::new();
        for ((username, dir), files) in groups {
            let Some(id) = wanted.get(&(username.clone(), dir.clone())) else { continue };
            let folder = split(&dir).1;
            // shortcut: assumes slskd's default layout (downloads/<remote folder name>/) and that Zuppa sees
            // slskd's downloads folder at the same path; read the actual file paths if that ever differs.
            items.push(folder_item(&files, *id, folder, format!("{}/{folder}", downloads_dir.trim_end_matches('/'))));
        }
        Ok(items)
    }
}

impl Slskd {
    /// Cancels and forgets every transfer of `link`'s folder. slskd has no API to delete the files themselves.
    pub async fn remove(&self, link: &str) -> anyhow::Result<()> {
        let Some((_, username, dir)) = parse_link(link) else { return Ok(()) };
        for user in self.get::<Vec<UserTransfers>>("transfers/downloads").await? {
            if user.username != username {
                continue;
            }
            for t in user.directories.into_iter().flat_map(|d| d.files).filter(|t| split(&t.filename).0 == dir) {
                let path = format!("transfers/downloads/{}/{}?remove=true", urlencode(username), t.id);
                self.req(reqwest::Method::DELETE, &path).send().await?.error_for_status()?;
            }
        }
        Ok(())
    }
}

fn folder_item(files: &[Transfer], id: i64, folder: &str, content_path: String) -> Torrent {
    let size: i64 = files.iter().map(|f| f.size).sum();
    let got: i64 = files.iter().map(|f| f.bytes_transferred).sum();
    let speed = files.iter().filter(|f| f.state == "InProgress").map(|f| f.average_speed).sum::<f64>() as i64;
    let done = |f: &&Transfer| f.state == "Completed, Succeeded";
    // qBittorrent state names, so Torrent::status() reads them.
    let state = if files.iter().all(|f| done(&f)) {
        "pausedUP"
    } else if files.iter().any(|f| f.state.starts_with("Completed") && !done(&f)) {
        "error"
    } else if files.iter().any(|f| f.state == "InProgress") {
        "downloading"
    } else {
        "queuedDL"
    };
    Torrent {
        name: folder.to_owned(),
        progress: if size > 0 { got as f64 / size as f64 } else { 0.0 },
        size,
        state: state.into(),
        dlspeed: speed,
        eta: if speed > 0 { (size - got) / speed } else { 8_640_000 },
        tags: String::new(),
        content_path,
        hash: String::new(),
        infohash_v1: String::new(),
        infohash_v2: String::new(),
        download_id: Some(id),
        client: String::new(),
    }
}

fn is_audio(filename: &str) -> bool {
    let ext = filename.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    crate::library::AUDIO.contains(&ext.as_str())
}

/// Groups search responses into one result per (user, folder); the title carries format words for scoring.
fn folders(client_id: i64, label: &str, responses: Vec<Response>) -> Vec<Release> {
    let mut out = Vec::new();
    for r in responses {
        let mut by_dir: HashMap<&str, Vec<&File>> = HashMap::new();
        for f in r.files.iter().filter(|f| is_audio(&f.filename)) {
            by_dir.entry(split(&f.filename).0).or_default().push(f);
        }
        for (dir, files) in by_dir {
            let flac = files.iter().any(|f| f.filename.to_ascii_lowercase().ends_with(".flac"));
            let format = if flac {
                "FLAC".to_owned()
            } else if files.iter().all(|f| f.filename.to_ascii_lowercase().ends_with(".mp3")) {
                let rate = files.iter().filter_map(|f| f.bit_rate).min().unwrap_or(0);
                if rate >= 320 { "MP3 320".into() } else { "MP3".into() }
            } else {
                String::new()
            };
            out.push(Release {
                title: format!("{} [{format}] ({} tracks, {})", dir.replace('\\', " / "), files.len(), r.username),
                link: link(client_id, &r.username, dir),
                size: files.iter().map(|f| f.size).sum(),
                files: Some(files.len() as i64),
                seeders: None,
                indexer: Some(label.to_owned()),
            });
        }
    }
    out
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_round_trips_odd_names() {
        let l = link(3, "dj:x 1", "@@a\\Artist\\2000 - Album: Live");
        assert_eq!(parse_link(&l), Some((3, "dj:x 1", "@@a\\Artist\\2000 - Album: Live")));
        assert_eq!(parse_link("magnet:?xt"), None);
        assert_eq!(parse_link("slskd:1:99:short"), None);
    }

    #[test]
    fn groups_folders_and_states() {
        let f = |n: &str, br| File { filename: n.into(), size: 10, bit_rate: br };
        let r = Response {
            username: "u".into(),
            files: vec![f("a\\Art\\Alb\\1.mp3", Some(320)), f("a\\Art\\Alb\\2.mp3", Some(320)), f("a\\Art\\Alb\\cover.jpg", None)],
        };
        let out = folders(1, "slskd", vec![r]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].title, "a / Art / Alb [MP3 320] (2 tracks, u)");
        assert_eq!(out[0].size, 20);

        let t = |state: &str| Transfer { id: String::new(), filename: "x\\1.flac".into(), size: 10, state: state.into(), bytes_transferred: 5, average_speed: 0.0 };
        assert_eq!(folder_item(&[t("Completed, Succeeded")], 1, "x", String::new()).status(), "Completed");
        assert_eq!(folder_item(&[t("Completed, Succeeded"), t("Completed, Errored")], 1, "x", String::new()).status(), "Error");
        assert_eq!(folder_item(&[t("Queued, Remotely")], 1, "x", String::new()).status(), "Queued");
    }
}
