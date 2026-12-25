//! Build shown in the navbar, and whether a newer one is published.
use crate::{AppError, AppState, auth::User};
use anyhow::Context;
use askama::Template;
use axum::{Router, response::Response, routing::get};
use serde_json::Value;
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

/// Nightly/release image: 1 if the published image is another build. Local image: commits on main this build lacks.
pub fn behind() -> u32 {
    if ENABLED.load(Ordering::Relaxed) { BEHIND.load(Ordering::Relaxed) } else { 0 }
}

pub fn routes() -> Router<AppState> {
    Router::new().route("/changelog", get(changelog))
}

#[derive(Template)]
#[template(path = "changelog.html")]
struct Changelog {
    /// GitHub's rendered, sanitized HTML; `None` without a release or notes.
    notes: Option<String>,
    failed: bool,
}

/// Release notes of the running version, for the dialog behind the navbar's version.
async fn changelog(_: User) -> Result<Response, AppError> {
    let (notes, failed) = match release_notes().await {
        Ok(notes) => (notes, false),
        Err(e) => {
            tracing::warn!("loading the changelog failed: {e:#}");
            (None, true)
        }
    };
    crate::render(&Changelog { notes, failed })
}

async fn release_notes() -> anyhow::Result<Option<String>> {
    let url = concat!("https://api.github.com/repos/Superredstone/Zuppa/releases/tags/v", env!("CARGO_PKG_VERSION"));
    // This media type adds `body_html`, so no Markdown parser is needed.
    let res = http().get(url).header("Accept", "application/vnd.github.html+json").send().await?;
    if res.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    Ok(notes(&res.error_for_status()?.json().await?))
}

fn notes(release: &Value) -> Option<String> {
    release["body_html"].as_str().filter(|b| !b.trim().is_empty()).map(String::from)
}

fn http() -> reqwest::Client {
    reqwest::Client::builder().user_agent(concat!("Zuppa/", env!("CARGO_PKG_VERSION"))).timeout(Duration::from_secs(20)).build().expect("http client")
}

pub fn start(db: sqlx::PgPool) {
    let Some(commit) = COMMIT.filter(|c| c.len() >= 7) else { return };
    tokio::spawn(async move {
        let http = http();
        let mut last: Option<std::time::Instant> = None;
        // Wakes every minute so turning checks back on takes effect soon; fetches at most every 6h.
        loop {
            let on = crate::library::setting(&db, CHECK).await.ok().flatten().as_deref() != Some("off");
            set_enabled(on);
            if on && last.is_none_or(|t| t.elapsed() >= Duration::from_secs(6 * 3600)) {
                last = Some(std::time::Instant::now());
                match fetch(&http, commit).await {
                    Ok(n) => BEHIND.store(n, Ordering::Relaxed),
                    Err(e) => tracing::debug!("update check failed: {e:#}"),
                }
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
}

async fn fetch(http: &reqwest::Client, commit: &str) -> anyhow::Result<u32> {
    let tag = match CHANNEL {
        Some("nightly") => "nightly",
        Some("release") => "latest",
        _ => {
            let url = format!("https://api.github.com/repos/Superredstone/Zuppa/compare/{commit}...main");
            return Ok(json(http.get(url)).await?["ahead_by"].as_u64().unwrap_or(0) as u32);
        }
    };
    outdated(&image_config(http, tag).await?, commit)
}

async fn json(req: reqwest::RequestBuilder) -> anyhow::Result<Value> {
    Ok(req.send().await?.error_for_status()?.json().await?)
}

/// Config (labels included) of the image published under `tag`; public, so an anonymous token is enough.
async fn image_config(http: &reqwest::Client, tag: &str) -> anyhow::Result<Value> {
    let token = json(http.get("https://ghcr.io/token?scope=repository:superredstone/zuppa:pull")).await?;
    let token = token["token"].as_str().context("no registry token")?;
    let get = |path: String| {
        json(
            http.get(format!("https://ghcr.io/v2/superredstone/zuppa/{path}"))
                .bearer_auth(token)
                .header("Accept", "application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json"),
        )
    };
    let index = get(format!("manifests/{tag}")).await?;
    // Every platform is built from the same commit, so the first one will do.
    let digest = index["manifests"][0]["digest"].as_str().context("no image in index")?;
    let manifest = get(format!("manifests/{digest}")).await?;
    let digest = manifest["config"]["digest"].as_str().context("no config in manifest")?;
    get(format!("blobs/{digest}")).await
}

fn outdated(config: &Value, commit: &str) -> anyhow::Result<u32> {
    let published =
        config["config"]["Labels"]["org.opencontainers.image.revision"].as_str().filter(|r| !r.is_empty()).context("published image has no revision label")?;
    Ok((published != commit) as u32)
}

/// Where the update tag links: the latest release, the published images, or main's commits for local builds.
pub fn updates_page() -> &'static str {
    match CHANNEL {
        Some("release") => "releases/latest",
        Some("nightly") => "pkgs/container/zuppa",
        _ => "commits/main",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outdated_compares_revision_label() {
        let config = serde_json::json!({"config": {"Labels": {"org.opencontainers.image.revision": "abc"}}});
        assert_eq!(outdated(&config, "abc").unwrap(), 0);
        assert_eq!(outdated(&config, "def").unwrap(), 1);
        assert!(outdated(&serde_json::json!({"config": {}}), "abc").is_err());
    }

    #[test]
    fn changelog_shows_notes_or_says_why_not() {
        let page = |notes, failed| Changelog { notes, failed }.render().unwrap();
        assert!(page(notes(&serde_json::json!({"body_html": "<p>New</p>"})), false).contains("<p>New</p>"));
        for empty in [serde_json::json!({"body_html": ""}), serde_json::json!({"body_html": null})] {
            assert!(page(notes(&empty), false).contains("No release notes"));
        }
        assert!(page(None, true).contains("Try again"));
    }
}
