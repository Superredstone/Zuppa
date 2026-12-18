//! MusicBrainz web service v2: artist search/lookup and release-group browse.
use anyhow::Context;
use serde::{Deserialize, de::DeserializeOwned};
use std::{sync::LazyLock, time::Duration};
use tokio::{
    sync::Mutex,
    time::{Instant, sleep_until},
};

const API: &str = "https://musicbrainz.org/ws/2";

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(concat!("Zuppa/", env!("CARGO_PKG_VERSION"), " (self-hosted music organizer)"))
        .timeout(Duration::from_secs(20))
        .build()
        .expect("reqwest client")
});
/// Time of the last request: MusicBrainz allows 1 request per second per client.
static LAST: Mutex<Option<Instant>> = Mutex::const_new(None);

#[derive(Deserialize)]
pub struct Artist {
    pub id: String,
    pub name: String,
    #[serde(rename = "sort-name")]
    pub sort_name: String,
    #[serde(default)]
    pub disambiguation: String,
    pub country: Option<String>,
}

#[derive(Deserialize)]
pub struct ReleaseGroup {
    pub id: String,
    pub title: String,
    #[serde(rename = "primary-type")]
    pub primary_type: Option<String>,
    #[serde(rename = "first-release-date", default)]
    pub first_release_date: String,
}

async fn get<T: DeserializeOwned>(path: &str, query: &[(&str, &str)]) -> anyhow::Result<T> {
    {
        let mut last = LAST.lock().await;
        if let Some(t) = *last {
            sleep_until(t + Duration::from_secs(1)).await;
        }
        *last = Some(Instant::now());
    }
    Ok(HTTP
        .get(format!("{API}/{path}"))
        .query(query)
        .query(&[("fmt", "json")])
        .send()
        .await
        .context("Could not reach MusicBrainz")?
        .error_for_status()?
        .json()
        .await?)
}

pub async fn search_artists(q: &str) -> anyhow::Result<Vec<Artist>> {
    #[derive(Deserialize)]
    struct Res {
        artists: Vec<Artist>,
    }
    Ok(get::<Res>("artist", &[("query", q), ("limit", "10")]).await?.artists)
}

pub async fn artist(mbid: &uuid::Uuid) -> anyhow::Result<Artist> {
    get(&format!("artist/{mbid}"), &[]).await
}

/// Albums and EPs of an artist, all pages.
pub async fn release_groups(mbid: &uuid::Uuid) -> anyhow::Result<Vec<ReleaseGroup>> {
    #[derive(Deserialize)]
    struct Page {
        #[serde(rename = "release-groups")]
        items: Vec<ReleaseGroup>,
        #[serde(rename = "release-group-count")]
        count: usize,
    }
    let (artist, mut all) = (mbid.to_string(), Vec::new());
    loop {
        let offset = all.len().to_string();
        let page: Page = get(
            "release-group",
            &[("artist", &artist), ("type", "album|ep"), ("limit", "100"), ("offset", &offset)],
        )
        .await?;
        let done = page.items.is_empty();
        all.extend(page.items);
        if done || all.len() >= page.count {
            return Ok(all);
        }
    }
}
