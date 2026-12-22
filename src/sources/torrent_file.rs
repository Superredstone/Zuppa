//! Info hashes of magnet links and `.torrent` files, so a torrent can be recognised once it is in the client.
use anyhow::{Context, bail};
use reqwest::{Url, header::LOCATION, redirect::Policy};
use sha1::{Digest, Sha1};
use sha2::Sha256;
use std::time::Duration;

const MAX_BYTES: usize = 10 << 20;
const MAX_REDIRECTS: usize = 5;
const MAX_DEPTH: usize = 64;

pub enum Source {
    Magnet(String),
    File(Vec<u8>),
}

pub struct Resolved {
    /// Lowercase hex: SHA-1 (v1 and hybrid torrents) or SHA-256 (v2 only).
    pub hash: String,
    pub source: Source,
}

/// Reads a magnet link's hash, or downloads the `.torrent` behind an http(s) link.
pub async fn resolve(link: &str) -> anyhow::Result<Resolved> {
    tokio::time::timeout(Duration::from_secs(30), fetch(link)).await.context("Downloading the .torrent took too long")?
}

/// Errors never name the link: it can carry an API key.
async fn fetch(link: &str) -> anyhow::Result<Resolved> {
    // Redirects are followed by hand, as one can lead to a magnet link.
    let http = reqwest::Client::builder().redirect(Policy::none()).build()?;
    let mut url = Url::parse(link).context("Not a torrent URL or magnet link")?;
    for _ in 0..=MAX_REDIRECTS {
        match url.scheme() {
            "magnet" => {
                let hash = magnet_hash(&url).context("The magnet link has no valid hash")?;
                return Ok(Resolved { hash, source: Source::Magnet(url.into()) });
            }
            "http" | "https" => {}
            _ => bail!("Not a torrent URL or magnet link"),
        }
        let mut res = http.get(url.clone()).send().await.map_err(|e| e.without_url()).context("Could not download the .torrent")?;
        if res.status().is_redirection() {
            let to = res.headers().get(LOCATION).context("The download link redirects to nowhere")?;
            url = url.join(std::str::from_utf8(to.as_bytes())?).context("The download link redirects to an invalid address")?;
            continue;
        }
        if !res.status().is_success() {
            bail!("The download link answered HTTP {}", res.status().as_u16());
        }
        let mut file = Vec::new();
        while let Some(chunk) = res.chunk().await.map_err(|e| e.without_url()).context("Could not download the .torrent")? {
            if file.len() + chunk.len() > MAX_BYTES {
                bail!("The .torrent is too large");
            }
            file.extend_from_slice(&chunk);
        }
        let hash = file_hash(&file).context("The download link did not return a valid .torrent")?;
        return Ok(Resolved { hash, source: Source::File(file) });
    }
    bail!("The download link redirects too many times")
}

/// The v1 hash if there is one, else the v2 one.
fn magnet_hash(url: &Url) -> Option<String> {
    let topics: Vec<String> =
        url.query_pairs().filter(|(k, _)| k == "xt" || k.starts_with("xt.")).map(|(_, v)| v.to_ascii_lowercase()).collect();
    let is_hex = |h: &str, len: usize| h.len() == len && h.bytes().all(|b| b.is_ascii_hexdigit());
    let v1 = topics.iter().filter_map(|t| t.strip_prefix("urn:btih:")).find_map(|h| match h.len() {
        32 => Some(hex(&data_encoding::BASE32.decode(h.to_ascii_uppercase().as_bytes()).ok()?)),
        _ => is_hex(h, 40).then(|| h.to_owned()),
    });
    // 1220: a multihash of type SHA-256, 32 bytes long.
    v1.or_else(|| topics.iter().filter_map(|t| t.strip_prefix("urn:btmh:1220")).find(|h| is_hex(h, 64)).map(str::to_owned))
}

/// Hashes the exact bytes of the file's `info` value.
fn file_hash(file: &[u8]) -> Option<String> {
    end(file, 0, 0)?;
    let info = get(file, b"info")?;
    if get(info, b"pieces").is_some() {
        Some(hex(&Sha1::digest(info)))
    } else if get(info, b"meta version") == Some(b"i2e") {
        Some(hex(&Sha256::digest(info)))
    } else {
        None
    }
}

fn hex(bytes: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(bytes)
}

/// Raw bytes of `key`'s value in a bencoded dictionary.
fn get<'a>(dict: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let mut at = dict.starts_with(b"d").then_some(1)?;
    while *dict.get(at)? != b'e' {
        let (k, value) = string(dict, at)?;
        at = end(dict, value, 0)?;
        if k == key {
            return dict.get(value..at);
        }
    }
    None
}

/// Where the bencoded value starting at `at` ends; None if it is malformed, cut short or nested too deep.
fn end(b: &[u8], mut at: usize, depth: usize) -> Option<usize> {
    match *b.get(at)? {
        b'i' => Some(at + b[at..].iter().position(|c| *c == b'e')? + 1),
        kind @ (b'l' | b'd') if depth < MAX_DEPTH => {
            at += 1;
            while *b.get(at)? != b'e' {
                if kind == b'd' {
                    at = string(b, at)?.1;
                }
                at = end(b, at, depth + 1)?;
            }
            Some(at + 1)
        }
        b'0'..=b'9' => Some(string(b, at)?.1),
        _ => None,
    }
}

/// The byte string at `at` and where it ends.
fn string(b: &[u8], at: usize) -> Option<(&[u8], usize)> {
    let colon = at + b.get(at..)?.iter().position(|c| *c == b':')?;
    let len: usize = std::str::from_utf8(&b[at..colon]).ok()?.parse().ok()?;
    let end = (colon + 1).checked_add(len)?;
    Some((b.get(colon + 1..end)?, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "c12fe1c06bba254a9dc9f519b335aa7c1367a88a";

    #[test]
    fn magnets() {
        let hash = |l: &str| magnet_hash(&Url::parse(l).unwrap());
        let v2 = "ab".repeat(32);
        assert_eq!(hash(&format!("magnet:?dn=x&xt=urn:btih:{}", HEX.to_uppercase())).as_deref(), Some(HEX));
        assert_eq!(hash(&format!("magnet:?xt=urn%3Abtih%3A{HEX}")).as_deref(), Some(HEX));
        assert_eq!(hash("magnet:?xt=urn:btih:YEX6DQDLXISUVHOJ6UM3GNNKPQJWPKEK").as_deref(), Some(HEX));
        assert_eq!(hash(&format!("magnet:?xt=urn:btmh:1220{v2}")), Some(v2.clone()));
        assert_eq!(hash(&format!("magnet:?xt.1=urn:btmh:1220{v2}&xt.2=urn:btih:{HEX}")).as_deref(), Some(HEX));
        assert_eq!(hash("magnet:?xt=urn:btih:ABC"), None);
        assert_eq!(hash("magnet:?dn=x"), None);
    }

    #[test]
    fn files() {
        let file = |info: &str| format!("d8:announce3:url4:info{info}e").into_bytes();
        let (v1, v2) = ("d4:name1:a6:pieces2:xxe", "d12:meta versioni2e4:name1:ae");
        let hybrid = "d12:meta versioni2e4:name1:a6:pieces2:xxe";
        assert_eq!(file_hash(&file(v1)), Some(hex(&Sha1::digest(v1))));
        assert_eq!(file_hash(&file(v2)), Some(hex(&Sha256::digest(v2))));
        assert_eq!(file_hash(&file(hybrid)), Some(hex(&Sha1::digest(hybrid))));
        // An `info` that isn't the top-level one doesn't count.
        assert_eq!(file_hash(format!("d1:ad4:info{v1}ee").as_bytes()), None);

        let whole = file(v1);
        assert!((0..whole.len()).all(|n| file_hash(&whole[..n]).is_none()));
        assert_eq!(file_hash(b"<html>login</html>"), None);
        assert_eq!(file_hash(b"d4:info99999999999999999999:xe"), None);
        assert_eq!(file_hash(format!("d4:info{}:xe", usize::MAX).as_bytes()), None);
        assert_eq!(file_hash(&b"l".repeat(1 << 20)), None);
    }
}
