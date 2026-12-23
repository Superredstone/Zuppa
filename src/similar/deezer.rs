//! Deezer's public API (no key). It has its own artist IDs, matched through the Deezer links MusicBrainz keeps.
use super::{Similar, Song};
use anyhow::Context;
use serde::{Deserialize, de::DeserializeOwned};
use sqlx::PgPool;
use std::{sync::LazyLock, time::Duration};
use uuid::Uuid;

use crate::metadata::{self, musicbrainz};

pub const KEY: &str = "deezer";
pub const LABEL: &str = "Deezer";

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| reqwest::Client::builder().timeout(Duration::from_secs(20)).build().expect("reqwest client"));

/// Deezer answers 200 to errors too, with `error` in place of `data`.
#[derive(Deserialize)]
struct Reply<T> {
    data: Option<Vec<T>>,
    error: Option<Error>,
}

#[derive(Deserialize)]
struct Error {
    code: i64,
    message: String,
}

/// Its code for an artist it doesn't have.
const NO_DATA: i64 = 800;

impl<T> Reply<T> {
    fn items(self) -> anyhow::Result<Vec<T>> {
        match self.error {
            Some(e) if e.code != NO_DATA => anyhow::bail!("Deezer: {} (code {})", e.message, e.code),
            _ => Ok(self.data.unwrap_or_default()),
        }
    }
}

#[derive(Deserialize)]
struct Artist {
    id: u64,
}

#[derive(Deserialize)]
struct Track {
    title: String,
    album: Album,
}

#[derive(Deserialize)]
struct Album {
    title: String,
}

/// A list Deezer has about the artist; empty when it doesn't know the artist.
async fn list<T: DeserializeOwned>(db: &PgPool, mbid: &Uuid, what: &str) -> anyhow::Result<Vec<T>> {
    let links = metadata::artist_links(db, mbid).await?;
    let Some(id) = links.iter().find_map(|l| artist_id(l)) else { return Ok(Vec::new()) };
    let url = format!("https://api.deezer.com/artist/{id}/{what}");
    HTTP.get(url).send().await.context("Could not reach Deezer")?.error_for_status()?.json::<Reply<T>>().await?.items()
}

pub async fn similar(db: &PgPool, mbid: &Uuid) -> anyhow::Result<Vec<Similar>> {
    let related: Vec<Artist> = list(db, mbid, "related?limit=20").await?;
    let urls: Vec<String> = related.iter().map(|a| format!("https://www.deezer.com/artist/{}", a.id)).collect();
    let mut found = musicbrainz::artists_by_link(&urls).await?;
    // Back in Deezer's order; those MusicBrainz has no link for are left out.
    Ok(urls.iter().filter_map(|u| found.remove(u)).map(|(mbid, name)| Similar { mbid, name }).collect())
}

pub async fn top_songs(db: &PgPool, mbid: &Uuid) -> anyhow::Result<Vec<Song>> {
    let tracks: Vec<Track> = list(db, mbid, "top?limit=20").await?;
    Ok(tracks.into_iter().map(|t| Song { title: t.title, album: t.album.title }).collect())
}

/// The ID in a link like `https://www.deezer.com/en/artist/415`.
fn artist_id(link: &str) -> Option<u64> {
    let (_, path) = link.split_once("deezer.com/")?;
    let (_, id) = path.split_once("artist/")?;
    id.split(['/', '?', '#']).next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_artist_links() {
        for link in ["https://www.deezer.com/artist/415", "http://deezer.com/en/artist/415/", "https://www.deezer.com/artist/415?utm=x"] {
            assert_eq!(artist_id(link), Some(415), "{link}");
        }
        for link in ["https://www.deezer.com/album/415", "https://open.spotify.com/artist/415", "https://www.deezer.com/artist/"] {
            assert_eq!(artist_id(link), None, "{link}");
        }
    }

    #[test]
    fn a_refused_request_is_not_an_empty_answer() {
        let read = |s| serde_json::from_str::<Reply<Artist>>(s).unwrap().items().map(|a| a.iter().map(|a| a.id).collect::<Vec<_>>());
        assert_eq!(read(r#"{"data":[{"id":182,"name":"x"},{"id":7}],"total":2}"#).unwrap(), [182, 7]);
        assert!(read(r#"{"error":{"type":"DataException","message":"no data","code":800}}"#).unwrap().is_empty());
        assert!(read(r#"{"error":{"type":"Exception","message":"Quota limit exceeded","code":4}}"#).is_err());
    }
}
