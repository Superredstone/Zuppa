//! Torznab indexer client (Prowlarr, Jackett): one feed URL plus an API key.
use anyhow::{Context, bail};
use quick_xml::{Reader, events::Event};
use std::time::Duration;

/// One search result from the indexer feed.
#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub title: String,
    /// Download URL of the .torrent, or a magnet link.
    pub link: String,
    pub size: i64,
    pub seeders: Option<i32>,
    pub indexer: Option<String>,
}

/// GET on the feed with the API key; returns HTTP status and body.
async fn get(url: &str, api_key: &str, params: &[(&str, &str)]) -> anyhow::Result<(u16, String)> {
    let url = url.trim().trim_end_matches('/');
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        bail!("The URL must start with http:// or https://");
    }
    let res = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?
        .get(url)
        .query(&[("apikey", api_key)])
        .query(params)
        .send()
        .await
        .map_err(|e| e.without_url()) // the URL carries the API key
        .with_context(|| format!("Could not reach the indexer at {url}"))?;
    let status = res.status().as_u16();
    Ok((status, res.text().await.unwrap_or_default()))
}

/// Fetches `?t=caps` to check the URL and API key; Torznab reports errors as `<error description="..."/>`, often with HTTP 200.
pub async fn test(url: &str, api_key: &str) -> anyhow::Result<()> {
    let (status, body) = get(url, api_key, &[("t", "caps")]).await?;
    check_caps(status, &body)
}

/// Free-text search in the Audio category (3000), e.g. "Artist Album".
pub async fn search(url: &str, api_key: &str, query: &str) -> anyhow::Result<Vec<Release>> {
    let (status, body) = get(url, api_key, &[("t", "search"), ("cat", "3000"), ("q", query)]).await?;
    if let Some(desc) = error_description(&body) {
        bail!("The indexer answered: {desc}");
    }
    if status != 200 {
        bail!("The indexer answered HTTP {status}");
    }
    parse_results(&body)
}

fn check_caps(status: u16, body: &str) -> anyhow::Result<()> {
    if let Some(desc) = error_description(body) {
        bail!("The indexer answered: {desc}");
    }
    match status {
        200 if body.contains("<caps") => Ok(()),
        200 => bail!("This is not a Torznab feed. Use the indexer's Torznab URL, ending in /api"),
        401 | 403 => bail!("The indexer rejected the API key"),
        code => bail!("The indexer answered HTTP {code}"),
    }
}

// shortcut: string search, fine for the one-attribute error element; parse_results uses quick-xml.
fn error_description(body: &str) -> Option<&str> {
    let rest = &body[body.find("<error")?..];
    let rest = &rest[rest.find("description=\"")? + 13..];
    Some(&rest[..rest.find('"')?])
}

/// Reads RSS `<item>`s: title, link (or enclosure url, or magneturl attr), size, seeders and indexer name.
/// Items without a title or link are skipped.
fn parse_results(body: &str) -> anyhow::Result<Vec<Release>> {
    let mut reader = Reader::from_str(body);
    let mut out = Vec::new();
    let mut item: Option<Release> = None;
    let mut text = String::new();
    loop {
        match reader.read_event().context("The indexer sent invalid XML")? {
            Event::Eof => break,
            Event::Start(e) => {
                if e.local_name().as_ref() == "item" {
                    item = Some(Release { title: String::new(), link: String::new(), size: 0, seeders: None, indexer: None });
                }
                text.clear();
            }
            Event::Empty(e) => {
                let Some(it) = item.as_mut() else { continue };
                let attr = |key: &str| {
                    e.attributes().flatten().find(|a| a.key.local_name().as_ref() == key).and_then(|a| a.normalized_value(quick_xml::XmlVersion::Implicit1_0).ok()).map(|v| v.into_owned())
                };
                match e.local_name().as_ref() {
                    "enclosure" if it.link.is_empty() => it.link = attr("url").unwrap_or_default(),
                    "attr" => match (attr("name").as_deref(), attr("value")) {
                        (Some("seeders"), Some(v)) => it.seeders = v.parse().ok(),
                        (Some("size"), Some(v)) if it.size == 0 => it.size = v.parse().unwrap_or(0),
                        (Some("magneturl"), Some(v)) if it.link.is_empty() => it.link = v,
                        _ => {}
                    },
                    _ => {}
                }
            }
            Event::Text(e) => text.push_str(&e.into_inner()),
            Event::CData(e) => text.push_str(&e.into_inner()),
            Event::GeneralRef(e) => {
                if let Ok(Some(c)) = e.resolve_char_ref() {
                    text.push(c);
                } else if let Some(s) = quick_xml::escape::resolve_predefined_entity(&e.into_inner()) {
                    text.push_str(s);
                }
            }
            Event::End(e) => {
                let name = e.local_name();
                match (name.as_ref(), item.as_mut()) {
                    ("item", Some(_)) => {
                        let it = item.take().unwrap();
                        if !it.title.is_empty() && !it.link.is_empty() {
                            out.push(it);
                        }
                    }
                    ("title", Some(it)) => it.title = text.trim().to_string(),
                    ("link", Some(it)) => it.link = text.trim().to_string(),
                    ("size", Some(it)) => it.size = text.trim().parse().unwrap_or(0),
                    ("jackettindexer" | "prowlarrindexer", Some(it)) => it.indexer = Some(text.trim().to_string()),
                    _ => {}
                }
                text.clear();
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Lowercase words without accents ("Beyoncé" → "beyonce"), joined by single spaces and padded
/// so `contains(" word ")` matches whole words.
// shortcut: only splits off accents; letters like ø, ß, æ stay as they are, add a table if searches miss.
pub(crate) fn words(s: &str) -> String {
    use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
    let s: String = s
        .nfd()
        .filter(|c| !is_combining_mark(*c))
        .flat_map(char::to_lowercase)
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    format!(" {} ", s.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Score of a result for one album, higher is better; None if the title doesn't name both
/// artist and album, or nobody seeds it. Format dominates, seeders (capped at 100) break ties.
pub fn score(r: &Release, artist: &str, album: &str) -> Option<i32> {
    let t = words(&r.title);
    if !t.contains(&words(artist)) || !t.contains(&words(album)) || r.seeders == Some(0) {
        return None;
    }
    let format = if t.contains(" flac ") || t.contains(" lossless ") {
        300
    } else if t.contains(" 320 ") {
        200
    } else if t.contains(" v0 ") {
        150
    } else if t.contains(" mp3 ") {
        100
    } else {
        0
    };
    Some(format + r.seeders.unwrap_or(0).min(100))
}

/// Prowlarr feeds are `{base}/{indexer id}/api`; returns `base` for such a URL.
pub fn prowlarr_base(url: &str) -> Option<&str> {
    let (base, id) = url.trim().trim_end_matches('/').strip_suffix("/api")?.rsplit_once('/')?;
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then_some(base)
}

/// Enabled Prowlarr indexers as (id, name), read with the same API key as the feed.
pub async fn prowlarr_indexers(base: &str, api_key: &str) -> anyhow::Result<Vec<(i64, String)>> {
    #[derive(serde::Deserialize)]
    struct Indexer {
        id: i64,
        name: String,
        enable: bool,
    }
    let list: Vec<Indexer> = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?
        .get(format!("{base}/api/v1/indexer"))
        .header("X-Api-Key", api_key)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(list.into_iter().filter(|i| i.enable).map(|i| (i.id, i.name)).collect())
}

/// An `indexers` row: a Torznab feed, and for a Prowlarr feed the Prowlarr indexers (`ids`) to search through it.
#[derive(sqlx::FromRow, Clone)]
pub struct IndexerRow {
    pub id: i64,
    pub name: String,
    pub url: String,
    pub api_key: String,
    pub enabled: bool,
    /// Comma-separated Prowlarr indexer ids; None = all.
    pub ids: Option<String>,
}

impl IndexerRow {
    pub async fn all(db: &sqlx::PgPool) -> sqlx::Result<Vec<Self>> {
        sqlx::query_as("SELECT * FROM indexers ORDER BY id").fetch_all(db).await
    }

    /// For a Prowlarr feed: its base URL and enabled Prowlarr indexers as (id, name, picked).
    pub async fn sources(&self) -> anyhow::Result<Option<(String, Vec<(i64, String, bool)>)>> {
        let Some(base) = prowlarr_base(&self.url) else { return Ok(None) };
        let list = prowlarr_indexers(base, &self.api_key).await.context("Could not list Prowlarr indexers")?;
        let picked: Option<Vec<i64>> = self.ids.as_ref().map(|v| v.split(',').filter_map(|i| i.parse().ok()).collect());
        let list = list.into_iter().map(|(i, n)| {
            let on = picked.as_ref().is_none_or(|p| p.contains(&i));
            (i, n, on)
        });
        Ok(Some((base.to_owned(), list.collect())))
    }

    /// (label, feed URL) to search, plus a problem to show: the picked Prowlarr indexers, or the feed itself.
    pub async fn feeds(&self) -> (Vec<(String, String)>, Option<String>) {
        match self.sources().await {
            Ok(Some((base, list))) => {
                let feeds: Vec<_> = list.into_iter().filter(|x| x.2).map(|(i, n, _)| (n, format!("{base}/{i}/api"))).collect();
                let err = feeds.is_empty().then(|| format!("{}: no Prowlarr indexer is ticked; pick some on the Indexers page.", self.name));
                (feeds, err)
            }
            Ok(None) => (vec![(self.name.clone(), self.url.clone())], None),
            Err(e) => (vec![(self.name.clone(), self.url.clone())], Some(format!("{}: {e:#}; searching the feed itself.", self.name))),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn prowlarr_base_needs_numeric_id() {
        assert_eq!(super::prowlarr_base("http://prowlarr:9696/12/api/"), Some("http://prowlarr:9696"));
        assert_eq!(super::prowlarr_base("http://jackett/api/v2.0/indexers/all/results/torznab/api"), None);
        assert_eq!(super::prowlarr_base("http://x/api"), None);
    }

    fn rel(title: &str, seeders: Option<i32>) -> super::Release {
        super::Release { title: title.into(), link: "x".into(), size: 0, seeders, indexer: None }
    }

    #[test]
    fn score_ignores_accents_and_case() {
        let r = rel("BEYONCE - Renaissance [FLAC]", Some(10));
        assert_eq!(super::score(&r, "Beyoncé", "RENAISSANCE"), Some(310));
        let r = rel("Sigur Rós - Ágætis byrjun FLAC", Some(1));
        assert_eq!(super::score(&r, "Sigur Ros", "Agaetis Byrjun"), None); // æ isn't split by NFD
        assert_eq!(super::score(&r, "Sigur Ros", "Ágætis byrjun"), Some(301));
    }

    #[test]
    fn rank_prefers_format_then_seeders_and_drops_misses() {
        let results = vec![
            rel("Daft Punk - Discovery (2001) [MP3 320]", Some(90)),
            rel("Daft.Punk-Discovery-2001-FLAC", Some(5)),
            rel("Daft Punk - Discovery [FLAC 24bit]", Some(50)),
            rel("Daft Punk - Homework [FLAC]", Some(500)),   // wrong album
            rel("Daft Punk - Discovery MP3", Some(0)),       // no seeders
            rel("Daft Punk - Discovery Deluxe", None),       // unknown format
            rel("Daft Punkers - Discovery FLAC", Some(9)),   // artist only as part of a word
        ];
        let mut titles: Vec<_> =
            results.into_iter().filter_map(|r| Some((super::score(&r, "Daft Punk", "Discovery")?, r.title))).collect();
        titles.sort_by_key(|(s, _)| std::cmp::Reverse(*s));
        assert_eq!(
            titles,
            [
                (350, "Daft Punk - Discovery [FLAC 24bit]".to_string()),
                (305, "Daft.Punk-Discovery-2001-FLAC".to_string()),
                (290, "Daft Punk - Discovery (2001) [MP3 320]".to_string()),
                (0, "Daft Punk - Discovery Deluxe".to_string()),
            ]
        );
    }

    #[test]
    fn check_caps_reads_errors_and_feeds() {
        assert!(super::check_caps(200, r#"<?xml version="1.0"?><caps><server title="Prowlarr"/></caps>"#).is_ok());
        let e = super::check_caps(200, r#"<error code="100" description="Invalid API Key"/>"#).unwrap_err();
        assert_eq!(e.to_string(), "The indexer answered: Invalid API Key");
        assert!(super::check_caps(200, "<html>login</html>").unwrap_err().to_string().contains("not a Torznab"));
        assert!(super::check_caps(401, "").unwrap_err().to_string().contains("API key"));
    }

    #[test]
    fn parse_results_reads_items() {
        let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
<channel><title>Prowlarr</title>
<item>
  <title>Artist &amp; Band - Album (2020) [FLAC]</title>
  <prowlarrindexer id="1">Some Tracker</prowlarrindexer>
  <size>312456789</size>
  <link>http://prowlarr:9696/1/download?link=abc&amp;file=x</link>
  <enclosure url="http://ignored" length="1" type="application/x-bittorrent"/>
  <torznab:attr name="seeders" value="42"/>
</item>
<item>
  <title><![CDATA[Other - Album MP3 320]]></title>
  <torznab:attr name="size" value="99"/>
  <torznab:attr name="magneturl" value="magnet:?xt=urn:btih:ABC"/>
</item>
<item><title>No link</title></item>
</channel></rss>"#;
        let r = super::parse_results(body).unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].title, "Artist & Band - Album (2020) [FLAC]");
        assert_eq!(r[0].link, "http://prowlarr:9696/1/download?link=abc&file=x");
        assert_eq!((r[0].size, r[0].seeders), (312456789, Some(42)));
        assert_eq!(r[0].indexer.as_deref(), Some("Some Tracker"));
        assert_eq!(r[1].title, "Other - Album MP3 320");
        assert_eq!((r[1].link.as_str(), r[1].size, r[1].seeders), ("magnet:?xt=urn:btih:ABC", 99, None));
    }
}
