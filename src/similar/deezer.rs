//! Deezer's public API (no key). It has its own artist IDs, matched through the Deezer links MusicBrainz keeps.
use super::Similar;
use anyhow::Context;
use serde::Deserialize;
use sqlx::PgPool;
use std::{sync::LazyLock, time::Duration};
use uuid::Uuid;

use crate::metadata::{self, musicbrainz};

pub const KEY: &str = "deezer";
pub const LABEL: &str = "Deezer";

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| reqwest::Client::builder().timeout(Duration::from_secs(20)).build().expect("reqwest client"));

/// Deezer answers 200 to errors too, with `error` in place of `data`.
#[derive(Deserialize)]
struct Reply {
    #[serde(default)]
    data: Vec<Artist>,
    error: Option<Error>,
}

#[derive(Deserialize)]
struct Artist {
    id: u64,
}

#[derive(Deserialize)]
struct Error {
    code: i64,
    message: String,
}

/// Its code for an artist it doesn't have.
const NO_DATA: i64 = 800;

pub async fn similar(db: &PgPool, mbid: &Uuid) -> anyhow::Result<Vec<Similar>> {
    let links = metadata::artist_links(db, mbid).await?;
    let Some(id) = links.iter().find_map(|l| artist_id(l)) else { return Ok(Vec::new()) };
    let reply: Reply = HTTP
        .get(format!("https://api.deezer.com/artist/{id}/related?limit=20"))
        .send()
        .await
        .context("Could not reach Deezer")?
        .error_for_status()?
        .json()
        .await?;
    let urls: Vec<String> = related(reply)?.iter().map(|id| format!("https://www.deezer.com/artist/{id}")).collect();
    let mut found = musicbrainz::artists_by_link(&urls).await?;
    // Back in Deezer's order; those MusicBrainz has no link for are left out.
    Ok(urls.iter().filter_map(|u| found.remove(u)).map(|(mbid, name)| Similar { mbid, name }).collect())
}

fn related(r: Reply) -> anyhow::Result<Vec<u64>> {
    match r.error {
        Some(e) if e.code != NO_DATA => anyhow::bail!("Deezer: {} (code {})", e.message, e.code),
        _ => Ok(r.data.into_iter().map(|a| a.id).collect()),
    }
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
        let read = |s| related(serde_json::from_str(s).unwrap());
        assert_eq!(read(r#"{"data":[{"id":182,"name":"x"},{"id":7}],"total":2}"#).unwrap(), [182, 7]);
        assert!(read(r#"{"error":{"type":"DataException","message":"no data","code":800}}"#).unwrap().is_empty());
        assert!(read(r#"{"error":{"type":"Exception","message":"Quota limit exceeded","code":4}}"#).is_err());
    }
}
