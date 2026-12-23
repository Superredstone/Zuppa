//! SkyHook, Lidarr's public metadata server: MusicBrainz data plus cached artist images, one request each.
use super::musicbrainz::{AlbumHit, Artist, ReleaseGroup};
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
    artistaliases: Vec<String>,
    #[serde(default)]
    disambiguation: String,
    #[serde(default)]
    images: Vec<Image>,
    #[serde(default)]
    links: Vec<Link>,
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
struct Link {
    target: String,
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
    #[serde(rename = "SecondaryTypes", default)]
    secondary_types: Vec<String>,
}

impl From<LArtist> for Artist {
    fn from(a: LArtist) -> Self {
        // Poster is the square-ish photo; fanart is a wide fallback. Logos and banners don't fit a thumbnail.
        let image = ["Poster", "Fanart"].iter().find_map(|k| a.images.iter().find(|i| i.kind == *k)).map(|i| i.url.clone());
        Artist { id: a.id, name: a.artistname, sort_name: a.sortname, disambiguation: a.disambiguation, country: None, aliases: a.artistaliases, image }
    }
}

async fn get<T: DeserializeOwned>(path: &str, query: &[(&str, &str)]) -> anyhow::Result<T> {
    Ok(HTTP.get(format!("{API}/{path}")).query(query).send().await.context("Could not reach SkyHook, the metadata server")?.error_for_status()?.json().await?)
}

pub async fn search_artists(q: &str) -> anyhow::Result<Vec<Artist>> {
    let r: Vec<LArtist> = get("search", &[("type", "artist"), ("query", q)]).await?;
    Ok(r.into_iter().map(Artist::from).collect())
}

#[derive(Deserialize)]
struct Hit {
    id: String,
    title: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    releasedate: Option<String>,
    #[serde(default)]
    releasestatuses: Vec<String>,
    artistid: String,
    #[serde(default)]
    artists: Vec<Named>,
}

#[derive(Deserialize)]
struct Named {
    id: String,
    artistname: String,
}

impl From<Hit> for AlbumHit {
    fn from(h: Hit) -> Self {
        AlbumHit {
            artist: h.artists.iter().find(|a| a.id == h.artistid).map(|a| a.artistname.clone()).unwrap_or_default(),
            id: h.id,
            title: h.title,
            primary_type: h.kind,
            date: h.releasedate.unwrap_or_default(),
            artist_id: h.artistid,
        }
    }
}

/// Official albums and EPs whose title matches.
pub async fn search_albums(q: &str) -> anyhow::Result<Vec<AlbumHit>> {
    let hits: Vec<Hit> = get("search", &[("type", "album"), ("query", q)]).await?;
    Ok(hits
        .into_iter()
        .filter(|h| matches!(h.kind.as_str(), "Album" | "EP" | "Single") && h.releasestatuses.iter().any(|s| s == "Official"))
        .map(AlbumHit::from)
        .collect())
}

pub async fn album(mbid: &uuid::Uuid) -> anyhow::Result<AlbumHit> {
    Ok(get::<Hit>(&format!("album/{mbid}"), &[]).await?.into())
}

pub async fn artist_links(mbid: &uuid::Uuid) -> anyhow::Result<Vec<String>> {
    let a: LArtist = get(&format!("artist/{mbid}"), &[]).await?;
    Ok(a.links.into_iter().map(|l| l.target).collect())
}

/// Every image SkyHook has for the artist, as (kind, URL): Poster, Fanart, Banner, Logo...
pub async fn artist_images(mbid: &uuid::Uuid) -> anyhow::Result<Vec<(String, String)>> {
    let a: LArtist = get(&format!("artist/{mbid}"), &[]).await?;
    Ok(a.images.into_iter().map(|i| (i.kind, i.url)).collect())
}

/// The artist and its official albums, EPs and singles.
pub async fn artist(mbid: &uuid::Uuid) -> anyhow::Result<(Artist, Vec<ReleaseGroup>)> {
    let mut a: LArtist = get(&format!("artist/{mbid}"), &[]).await?;
    let groups = std::mem::take(&mut a.albums)
        .into_iter()
        // Bootleg-only groups (live tapes and the like) are typed Album too; keep groups with an official release.
        .filter(|g| matches!(g.kind.as_str(), "Album" | "EP" | "Single") && g.statuses.iter().any(|s| s == "Official"))
        .map(|g| ReleaseGroup {
            id: g.id,
            title: g.title,
            primary_type: Some(g.kind),
            first_release_date: g.release_date.unwrap_or_default(),
            secondary_types: g.secondary_types,
        })
        .collect();
    Ok((a.into(), groups))
}

#[derive(Deserialize)]
struct LAlbum {
    #[serde(default)]
    releasedate: Option<String>,
    #[serde(rename = "Releases", default)]
    releases: Vec<LRelease>,
}

#[derive(Deserialize)]
struct LRelease {
    #[serde(rename = "Status", default)]
    status: String,
    #[serde(rename = "ReleaseDate", default)]
    date: Option<String>,
    #[serde(rename = "Media", default)]
    media: Vec<LMedium>,
    #[serde(rename = "Tracks", default)]
    tracks: Vec<LTrack>,
}

#[derive(Deserialize)]
struct LMedium {
    #[serde(rename = "Position")]
    position: i32,
    #[serde(rename = "Format", default)]
    format: Option<String>,
}

#[derive(Deserialize)]
struct LTrack {
    #[serde(rename = "RecordingId")]
    recording_id: String,
    #[serde(rename = "TrackName")]
    title: String,
    #[serde(rename = "TrackPosition")]
    position: i32,
    #[serde(rename = "DurationMs", default)]
    length_ms: Option<i32>,
    #[serde(rename = "MediumNumber")]
    disc: i32,
}

/// First release date of a release group ("" when unknown); the artist listing leaves some out.
pub async fn release_group_date(mbid: &uuid::Uuid) -> anyhow::Result<String> {
    Ok(get::<LAlbum>(&format!("album/{mbid}"), &[]).await?.releasedate.unwrap_or_default())
}

/// Tracklist of a release group, taken from its earliest official release (like the MusicBrainz one).
pub async fn tracklist(release_group: &str) -> anyhow::Result<Vec<super::musicbrainz::Track>> {
    let a: LAlbum = get(&format!("album/{release_group}"), &[]).await?;
    let Some(r) = a.releases.into_iter().filter(|r| r.status == "Official").min_by_key(|r| {
        let d = r.date.clone().unwrap_or_default();
        (d.is_empty(), d)
    }) else {
        return Ok(Vec::new());
    };
    let media = r.media;
    Ok(r.tracks
        .into_iter()
        .map(|t| super::musicbrainz::Track {
            format: media.iter().find(|m| m.position == t.disc).and_then(|m| m.format.clone()).filter(|f| !f.is_empty()),
            disc: t.disc,
            position: t.position,
            title: t.title,
            recording_id: t.recording_id,
            length_ms: t.length_ms,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_aliases() {
        let artist = |json: &str| Artist::from(serde_json::from_str::<LArtist>(&format!(r#"{{"id":"1","artistname":"A","sortname":"A"{json}}}"#)).unwrap());
        assert_eq!(artist(r#","artistaliases":["MTH","Hormone"]"#).aliases, ["MTH", "Hormone"]);
        assert!(artist("").aliases.is_empty());
    }
}
