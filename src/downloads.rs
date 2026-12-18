//! Downloads page: live status of the torrents Zuppa sent to qBittorrent.
use askama::Template;
use axum::{Router, extract::State, response::Response, routing::get};

use crate::{AppError, AppState, auth::User, render, sources::qbittorrent::{Qbit, Torrent}};

pub fn routes() -> Router<AppState> {
    Router::new().route("/downloads", get(page)).route("/downloads/list", get(list))
}

#[derive(Template)]
#[template(path = "downloads.html")]
struct DownloadsPage {
    user: Option<User>,
}

async fn page(user: User) -> Result<Response, AppError> {
    render(DownloadsPage { user: Some(user) })
}

#[derive(Template)]
#[template(path = "downloads_list.html")]
struct DownloadsList {
    torrents: Vec<Torrent>,
    /// Shown instead of the table when qBittorrent is missing or unreachable.
    error: Option<String>,
}

/// htmx fragment, polled every 3s by the page.
async fn list(_: User, State(s): State<AppState>) -> Result<Response, AppError> {
    let fetched = async {
        match Qbit::from_settings(&s.db).await? {
            Some(q) => q.torrents().await,
            None => anyhow::bail!("qBittorrent is not configured; set it up in Settings."),
        }
    };
    match fetched.await {
        Ok(torrents) => render(DownloadsList { torrents, error: None }),
        Err(e) => render(DownloadsList { torrents: vec![], error: Some(format!("{e:#}")) }),
    }
}

/// "1.2 GB"-style size.
pub fn human_bytes(b: i64) -> String {
    let mut v = b as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if v < 1024.0 {
            return format!("{v:.1} {unit}");
        }
        v /= 1024.0;
    }
    format!("{v:.1} TB")
}

/// "1h 05m"-style ETA; qBittorrent sends 8640000 for unknown.
pub fn human_eta(secs: i64) -> String {
    match secs {
        s if !(0..8_640_000).contains(&s) => "∞".into(),
        s if s >= 3600 => format!("{}h {:02}m", s / 3600, s % 3600 / 60),
        s => format!("{}m {:02}s", s / 60, s % 60),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn humanizes() {
        assert_eq!(super::human_bytes(512), "512.0 B");
        assert_eq!(super::human_bytes(1536 * 1024), "1.5 MB");
        assert_eq!(super::human_eta(3900), "1h 05m");
        assert_eq!(super::human_eta(8_640_000), "∞");
    }
}
