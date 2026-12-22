//! Minimal qBittorrent Web API v2 client.
use anyhow::{Context, bail};
use std::time::Duration;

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
    /// Comma-separated, e.g. "zuppa, zuppa:12".
    pub tags: String,
    /// The torrent's file, or its top folder, as qBittorrent sees it.
    pub content_path: String,
    #[serde(default)]
    pub hash: String,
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
    /// The `downloads` row id from its `zuppa:<id>` tag.
    pub fn download_id(&self) -> Option<i64> {
        self.tags.split(',').find_map(|t| t.trim().strip_prefix("zuppa:")?.parse().ok())
    }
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
            .with_context(|| format!("Could not reach qBittorrent at {url}"))?;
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

    /// Adds a torrent by URL or magnet link; qBittorrent fetches the .torrent itself.
    /// Category `TAG`, tagged `TAG` and `zuppa:<download_id>` (qBittorrent creates both if missing).
    pub async fn add(&self, link: &str, download_id: i64) -> anyhow::Result<()> {
        let tags = format!("{TAG},{TAG}:{download_id}");
        let res = self
            .http
            .post(format!("{}/api/v2/torrents/add", self.url))
            .form(&[("urls", link), ("category", TAG), ("tags", &tags)])
            .send()
            .await?;
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        // Older versions answer 200 "Fails." instead of an error status.
        if !status.is_success() || body.trim() == "Fails." {
            bail!("qBittorrent refused the torrent (HTTP {status}): {}", body.trim());
        }
        Ok(())
    }

    /// Makes a torrent added outside Zuppa download `download_id`, replacing a stale `zuppa:<id>` tag.
    /// Leaves its category alone: with Automatic Torrent Management a new one can move its files.
    pub async fn adopt(&self, t: &Torrent, download_id: i64) -> anyhow::Result<()> {
        self.untag(t).await?;
        self.set_tags("addTags", &t.hash, &format!("{TAG},{TAG}:{download_id}")).await
    }

    /// Forgets the torrent tagged `zuppa:<download_id>` but leaves it running.
    pub async fn release(&self, download_id: i64) -> anyhow::Result<()> {
        match self.torrents().await?.into_iter().find(|t| t.download_id() == Some(download_id)) {
            Some(t) => self.untag(&t).await,
            None => Ok(()),
        }
    }

    /// Takes Zuppa's own tags off, leaving the user's.
    async fn untag(&self, t: &Torrent) -> anyhow::Result<()> {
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

    /// Deletes the torrent tagged `zuppa:<download_id>`, with its downloaded data when `delete_files`.
    pub async fn remove(&self, download_id: i64, delete_files: bool) -> anyhow::Result<()> {
        let Some(t) = self.torrents().await?.into_iter().find(|t| t.download_id() == Some(download_id)) else { return Ok(()) };
        self.http
            .post(format!("{}/api/v2/torrents/delete", self.url))
            .form(&[("hashes", t.hash.as_str()), ("deleteFiles", if delete_files { "true" } else { "false" })])
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }
}
