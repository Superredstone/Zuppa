//! Minimal qBittorrent Web API v2 client.
use super::torrent_file::{Resolved, Source};
use anyhow::{Context, bail};
use reqwest::multipart::{Form, Part};
use std::{collections::{HashMap, HashSet}, time::Duration};

/// Tag put on every torrent Zuppa adds, so the Downloads page lists only ours.
pub const TAG: &str = "zuppa";

/// One row of `/api/v2/torrents/info` (only the fields Zuppa uses).
#[derive(serde::Deserialize)]
pub struct Torrent {
    pub name: String,
    /// 0.0 to 1.0
    pub progress: f64,
    pub size: i64,
    pub state: String,
    /// Bytes per second.
    pub dlspeed: i64,
    /// Seconds; 8640000 means unknown.
    pub eta: i64,
    /// Comma-separated, e.g. "zuppa, mine".
    pub tags: String,
    /// The torrent's file, or its top folder, as qBittorrent sees it.
    pub content_path: String,
    #[serde(default)]
    pub hash: String,
    /// Empty when the torrent has none of that version.
    #[serde(default)]
    pub infohash_v1: String,
    #[serde(default)]
    pub infohash_v2: String,
    /// Its `downloads` row (set by Zuppa).
    #[serde(skip)]
    pub download_id: Option<i64>,
    /// Name of the download client it came from (set by Zuppa).
    #[serde(skip)]
    pub client: String,
}

impl Torrent {
    pub fn percent(&self) -> i64 {
        (self.progress * 100.0).floor() as i64
    }
    /// Human state; see the `state` values in the qBittorrent Web API docs.
    pub fn status(&self) -> &'static str {
        match self.state.as_str() {
            "error" | "missingFiles" => "Error",
            "uploading" | "stalledUP" | "forcedUP" | "queuedUP" | "checkingUP" => "Seeding",
            "pausedUP" | "stoppedUP" => "Completed",
            "pausedDL" | "stoppedDL" => "Paused",
            "stalledDL" => "Stalled",
            "metaDL" | "forcedMetaDL" => "Fetching metadata",
            "queuedDL" => "Queued",
            "checkingDL" | "checkingResumeData" | "moving" => "Checking",
            _ => "Downloading",
        }
    }
    pub fn done(&self) -> bool {
        matches!(self.status(), "Seeding" | "Completed")
    }
    /// Tagged as Zuppa's, so the Downloads page lists it.
    pub fn listed(&self) -> bool {
        self.tags.split(',').any(|t| t.trim() == TAG)
    }
    /// The hash to store: the one of its magnet link or file, as `torrent_file` reads it.
    pub fn info_hash(&self) -> &str {
        [&self.infohash_v1, &self.infohash_v2].into_iter().find(|h| !h.is_empty()).unwrap_or(&self.hash)
    }
    /// Its `zuppa:<id>` tags; Zuppa used to give every torrent one.
    fn old_tags(&self) -> impl Iterator<Item = (&str, i64)> {
        self.tags.split(',').filter_map(|t| Some((t.trim(), old_tag(t)?)))
    }
}

fn old_tag(tag: &str) -> Option<i64> {
    tag.trim().strip_prefix("zuppa:")?.parse().ok()
}

/// Sets each torrent's `download_id` from `rows` (id, hash): the newest row with one of its hashes, else the row
/// without a hash that an old `zuppa:<id>` tag names.
pub fn link_rows(torrents: &mut [Torrent], rows: &[(i64, String)]) {
    let mut by_hash: HashMap<&str, i64> = HashMap::new();
    for (id, hash) in rows.iter().filter(|(_, h)| !h.is_empty()) {
        by_hash.entry(hash).and_modify(|i| *i = (*i).max(*id)).or_insert(*id);
    }
    let unhashed: HashSet<i64> = rows.iter().filter(|(_, h)| h.is_empty()).map(|(id, _)| *id).collect();
    for t in torrents {
        // `hash` can change once a hybrid magnet gets its metadata, so any of the three counts.
        let found = [&t.infohash_v1, &t.infohash_v2, &t.hash].into_iter().filter_map(|h| by_hash.get(h.as_str()).copied()).max();
        t.download_id = found.or_else(|| t.old_tags().map(|(_, id)| id).find(|id| unhashed.contains(id)));
    }
}

/// The `zuppa:<id>` tags among `tags` that nothing needs: a torrent without a row may belong to another Zuppa.
pub fn unneeded_tags(tags: Vec<String>, torrents: &[Torrent]) -> Vec<String> {
    let needed: HashSet<&str> = torrents.iter().filter(|t| t.download_id.is_none()).flat_map(|t| t.old_tags().map(|(tag, _)| tag)).collect();
    tags.into_iter().filter(|t| old_tag(t).is_some() && !needed.contains(t.as_str())).collect()
}

pub struct Qbit {
    http: reqwest::Client,
    url: String,
}

impl Qbit {
    /// Logs in; the session cookie (SID) is kept by the client's cookie store.
    pub async fn login(url: &str, username: &str, password: &str) -> anyhow::Result<Self> {
        let url = url.trim().trim_end_matches('/').to_owned();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            bail!("The URL must start with http:// or https://");
        }
        let http = reqwest::Client::builder()
            .cookie_store(true)
            .timeout(Duration::from_secs(10))
            .build()?;
        let res = http
            .post(format!("{url}/api/v2/auth/login"))
            .form(&[("username", username), ("password", password)])
            .send()
            .await
            .with_context(|| format!("Could not reach qBittorrent at {}", super::shown(&url)))?;
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        match (status.as_u16(), body.trim()) {
            // Older versions answer 200 "Ok.", newer ones 204.
            (200, "Ok.") | (204, _) => Ok(Self { http, url }),
            // Older versions answer 200 "Fails.", newer ones 401.
            (200 | 401, _) => bail!("qBittorrent rejected the username or password"),
            (403, _) => bail!("qBittorrent banned this IP after too many failed logins"),
            (code, _) => bail!("qBittorrent answered HTTP {code}. Is this the Web UI address?"),
        }
    }

    pub async fn version(&self) -> anyhow::Result<String> {
        Ok(self
            .http
            .get(format!("{}/api/v2/app/version", self.url))
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?)
    }

    /// Torrents Zuppa added (tagged `TAG`), newest first.
    pub async fn torrents(&self) -> anyhow::Result<Vec<Torrent>> {
        self.info(&[("tag", TAG)]).await
    }

    /// Every torrent, whoever added it, newest first.
    pub async fn all(&self) -> anyhow::Result<Vec<Torrent>> {
        self.info(&[]).await
    }

    async fn info(&self, filter: &[(&str, &str)]) -> anyhow::Result<Vec<Torrent>> {
        Ok(self
            .http
            .get(format!("{}/api/v2/torrents/info", self.url))
            .query(filter)
            .query(&[("sort", "added_on"), ("reverse", "true")])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    /// Adds a torrent in category `TAG`, tagged `TAG` (qBittorrent creates both if missing).
    pub async fn add(&self, torrent: &Resolved) -> anyhow::Result<()> {
        let form = Form::new().text("category", TAG).text("tags", TAG);
        let form = match &torrent.source {
            Source::Magnet(link) => form.text("urls", link.clone()),
            Source::File(file) => form.part("torrents", Part::bytes(file.clone()).file_name("zuppa.torrent").mime_str("application/x-bittorrent")?),
        };
        let res = self.http.post(format!("{}/api/v2/torrents/add", self.url)).multipart(form).send().await?;
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        // Older versions answer 200 "Fails." instead of an error status.
        if !status.is_success() || body.trim() == "Fails." {
            bail!("qBittorrent refused the torrent, maybe because it already has it (HTTP {status}): {}", body.trim());
        }
        Ok(())
    }

    /// Marks a torrent added outside Zuppa as Zuppa's.
    /// Leaves its category alone: with Automatic Torrent Management a new one can move its files.
    pub async fn adopt(&self, t: &Torrent) -> anyhow::Result<()> {
        self.untag(t).await?;
        self.set_tags("addTags", &t.hash, TAG).await
    }

    /// Every tag qBittorrent knows, used or not.
    pub async fn tags(&self) -> anyhow::Result<Vec<String>> {
        Ok(self.http.get(format!("{}/api/v2/torrents/tags", self.url)).send().await?.error_for_status()?.json().await?)
    }

    /// Deletes tags altogether, which also takes them off their torrents.
    pub async fn delete_tags(&self, tags: &[String]) -> anyhow::Result<()> {
        self.http
            .post(format!("{}/api/v2/torrents/deleteTags", self.url))
            .form(&[("tags", tags.join(","))])
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Takes Zuppa's own tags off, leaving the user's.
    pub async fn untag(&self, t: &Torrent) -> anyhow::Result<()> {
        let ours: Vec<_> = t.tags.split(',').map(str::trim).filter(|x| *x == TAG || x.starts_with("zuppa:")).collect();
        // Without tags qBittorrent would remove all of them.
        if ours.is_empty() { Ok(()) } else { self.set_tags("removeTags", &t.hash, &ours.join(",")).await }
    }

    async fn set_tags(&self, action: &str, hash: &str, tags: &str) -> anyhow::Result<()> {
        self.http
            .post(format!("{}/api/v2/torrents/{action}", self.url))
            .form(&[("hashes", hash), ("tags", tags)])
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Deletes the torrent, with its downloaded data when `delete_files`.
    pub async fn remove(&self, t: &Torrent, delete_files: bool) -> anyhow::Result<()> {
        self.http
            .post(format!("{}/api/v2/torrents/delete", self.url))
            .form(&[("hashes", t.hash.as_str()), ("deleteFiles", if delete_files { "true" } else { "false" })])
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(hashes: [&str; 3], tags: &str) -> Torrent {
        serde_json::from_value(serde_json::json!({ "name": "", "progress": 1.0, "size": 0, "state": "stalledUP", "dlspeed": 0, "eta": 0, "content_path": "",
            "tags": tags, "hash": hashes[0], "infohash_v1": hashes[1], "infohash_v2": hashes[2] })).unwrap()
    }

    #[test]
    fn links_rows_by_hash_then_old_tag() {
        let rows = [(1, "aa".to_owned()), (4, "aa".to_owned()), (2, "bb".to_owned()), (3, String::new()), (5, "cc".to_owned())];
        let id = |t: Torrent| {
            let mut all = [t];
            link_rows(&mut all, &rows);
            all[0].download_id
        };
        assert_eq!(id(t(["aa", "", ""], "zuppa")), Some(4));
        assert_eq!(id(t(["x", "bb", "y"], "zuppa")), Some(2));
        assert_eq!(id(t(["x", "", "bb"], "zuppa")), Some(2));
        assert_eq!(id(t(["x", "x", ""], "zuppa, zuppa:3")), Some(3));
        // The hash wins, and a row with another hash isn't this torrent's.
        assert_eq!(id(t(["bb", "bb", ""], "zuppa, zuppa:3")), Some(2));
        assert_eq!(id(t(["x", "x", ""], "zuppa, zuppa:5")), None);
        assert_eq!(id(t(["x", "", ""], "zuppa")), None);
    }

    #[test]
    fn deletes_only_unneeded_old_tags() {
        let mut torrents = [t(["a", "a", ""], "zuppa, zuppa:1"), t(["b", "b", ""], "zuppa, zuppa:2")];
        link_rows(&mut torrents, &[(1, String::new())]);
        let tags = ["zuppa", "zuppa:1", "zuppa:2", "zuppa:3", "zuppa:x", "mine"].map(str::to_owned).to_vec();
        assert_eq!(unneeded_tags(tags, &torrents), ["zuppa:1", "zuppa:3"]);
    }
}
