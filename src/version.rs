//! Build shown in the navbar, and whether GitHub's main is ahead of it.
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

/// Commit baked in by the Dockerfile; `None` for local `cargo run` builds.
const COMMIT: Option<&str> = option_env!("ZUPPA_COMMIT");
const CHANNEL: Option<&str> = option_env!("ZUPPA_CHANNEL");
static BEHIND: AtomicU32 = AtomicU32::new(0);
static ENABLED: AtomicBool = AtomicBool::new(true);
/// Settings key; anything but "off" means on.
pub const CHECK: &str = "updates.check";

pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

pub fn label() -> String {
    match (COMMIT, CHANNEL) {
        (Some(c), Some("nightly")) if c.len() >= 7 => format!("nightly-{}", &c[..7]),
        (_, Some("release")) => format!("v{}", env!("CARGO_PKG_VERSION")),
        (Some(c), _) if c.len() >= 7 => format!("v{} ({})", env!("CARGO_PKG_VERSION"), &c[..7]),
        _ => format!("v{} (dev)", env!("CARGO_PKG_VERSION")),
    }
}

/// Nightly/local image: commits on main this build lacks. Release: 1 if a newer release exists.
pub fn behind() -> u32 {
    if ENABLED.load(Ordering::Relaxed) { BEHIND.load(Ordering::Relaxed) } else { 0 }
}

pub fn start(db: sqlx::PgPool) {
    let Some(commit) = COMMIT.filter(|c| c.len() >= 7) else { return };
    tokio::spawn(async move {
        let http = reqwest::Client::builder()
            .user_agent(concat!("Zuppa/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(20))
            .build()
            .expect("http client");
        let release = CHANNEL == Some("release");
        let url = if release {
            "https://api.github.com/repos/Superredstone/Zuppa/releases/latest".to_string()
        } else {
            format!("https://api.github.com/repos/Superredstone/Zuppa/compare/{commit}...main")
        };
        let mut last: Option<std::time::Instant> = None;
        // Wakes every minute so turning checks back on takes effect soon; fetches at most every 6h.
        loop {
            let on = crate::library::setting(&db, CHECK).await.ok().flatten().as_deref() != Some("off");
            set_enabled(on);
            if on && last.is_none_or(|t| t.elapsed() >= Duration::from_secs(6 * 3600)) {
                last = Some(std::time::Instant::now());
                match fetch(&http, &url, release).await {
                    Ok(n) => BEHIND.store(n, Ordering::Relaxed),
                    Err(e) => tracing::debug!("update check failed: {e:#}"),
                }
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
}

async fn fetch(http: &reqwest::Client, url: &str, release: bool) -> anyhow::Result<u32> {
    let v: serde_json::Value = http.get(url).send().await?.error_for_status()?.json().await?;
    if release {
        let tag = v["tag_name"].as_str().unwrap_or_default().trim_start_matches('v');
        return Ok((!tag.is_empty() && tag != env!("CARGO_PKG_VERSION")) as u32);
    }
    Ok(v["ahead_by"].as_u64().unwrap_or(0) as u32)
}

/// Where the update tag links: the latest release for release builds, main's commits otherwise.
pub fn updates_page() -> &'static str {
    if CHANNEL == Some("release") { "releases/latest" } else { "commits/main" }
}
