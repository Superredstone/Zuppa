//! Lidarr's public metadata server (SkyHook): MusicBrainz data plus cached artist images, one request each.
use super::musicbrainz::{Artist, ReleaseGroup};
use anyhow::Context;
use serde::{Deserialize, de::DeserializeOwned};
use std::{sync::LazyLock, time::Duration};

const API: &str = "https://api.lidarr.audio/api/v0.4";

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(concat!("Zuppa/", env!("CARGO_PKG_VERSION"), " (self-hosted music organizer)"))
        .timeout(Duration::from_secs(20))
        .build()
        .expect("reqwest client")
});

#[derive(Deserialize)]
struct LArtist {
    id: String,
    artistname: String,
    sortname: String,
    #[serde(default)]
    disambiguation: String,
    #[serde(default)]
    images: Vec<Image>,
    #[serde(rename = "Albums", default)]
    albums: Vec<Album>,
}

#[derive(Deserialize)]
struct Image {
    #[serde(rename = "CoverType")]
    kind: String,
    #[serde(rename = "Url")]
    url: String,
}

#[derive(Deserialize)]
struct Album {
    #[serde(rename = "Id")]
    id: String,
    #[serde(rename = "Title")]
    title: String,
    #[serde(rename = "Type")]
    kind: String,
    #[serde(rename = "ReleaseDate", default)]
    release_date: Option<String>,
    #[serde(rename = "ReleaseStatuses", default)]
    statuses: Vec<String>,
}

impl From<LArtist> for Artist {
    fn from(a: LArtist) -> Self {
        // Poster is the square-ish photo; fanart is a wide fallback. Logos and banners don't fit a thumbnail.
        let image = ["Poster", "Fanart"]
            .iter()
            .find_map(|k| a.images.iter().find(|i| i.kind == *k))
            .map(|i| i.url.clone());
        Artist { id: a.id, name: a.artistname, sort_name: a.sortname, disambiguation: a.disambiguation, country: None, image }
    }
}

async fn get<T: DeserializeOwned>(path: &str, query: &[(&str, &str)]) -> anyhow::Result<T> {
    Ok(HTTP
        .get(format!("{API}/{path}"))
        .query(query)
        .send()
        .await
        .context("Could not reach the Lidarr metadata server")?
        .error_for_status()?
        .json()
        .await?)
}

pub async fn search_artists(q: &str) -> anyhow::Result<Vec<Artist>> {
    let r: Vec<LArtist> = get("search", &[("type", "artist"), ("query", q)]).await?;
    Ok(r.into_iter().map(Artist::from).collect())
}

/// The artist and its official albums and EPs.
pub async fn artist(mbid: &uuid::Uuid) -> anyhow::Result<(Artist, Vec<ReleaseGroup>)> {
    let mut a: LArtist = get(&format!("artist/{mbid}"), &[]).await?;
    let groups = std::mem::take(&mut a.albums)
        .into_iter()
        // Bootleg-only groups (live tapes and the like) are typed Album too; keep groups with an official release.
        .filter(|g| (g.kind == "Album" || g.kind == "EP") && g.statuses.iter().any(|s| s == "Official"))
        .map(|g| ReleaseGroup {
            id: g.id,
            title: g.title,
            primary_type: Some(g.kind),
            first_release_date: g.release_date.unwrap_or_default(),
        })
        .collect();
    Ok((a.into(), groups))
}
