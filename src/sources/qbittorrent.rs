//! Minimal qBittorrent Web API v2 client.
use anyhow::{Context, bail};
use std::time::Duration;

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

    /// Adds a torrent by URL or magnet link; qBittorrent fetches the .torrent itself.
    pub async fn add(&self, link: &str) -> anyhow::Result<()> {
        let res = self
            .http
            .post(format!("{}/api/v2/torrents/add", self.url))
            .form(&[("urls", link)])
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
}
