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
    /// Number of files, when the source says (Torznab `files` attr, slskd folder); for MB-per-file limits.
    pub files: Option<i64>,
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
        .with_context(|| format!("Could not reach the indexer at {}", super::shown(url)))?;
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
                    item = Some(Release { title: String::new(), link: String::new(), size: 0, files: None, seeders: None, indexer: None });
                }
                text.clear();
            }
            Event::Empty(e) => {
                let Some(it) = item.as_mut() else { continue };
                let attr = |key: &str| {
                    e.attributes()
                        .flatten()
                        .find(|a| a.key.local_name().as_ref() == key)
                        .and_then(|a| a.normalized_value(quick_xml::XmlVersion::Implicit1_0).ok())
                        .map(|v| v.into_owned())
                };
                match e.local_name().as_ref() {
                    "enclosure" if it.link.is_empty() => it.link = attr("url").unwrap_or_default(),
                    "attr" => match (attr("name").as_deref(), attr("value")) {
                        (Some("seeders"), Some(v)) => it.seeders = v.parse().ok(),
                        (Some("size"), Some(v)) if it.size == 0 => it.size = v.parse().unwrap_or(0),
                        (Some("files"), Some(v)) => it.files = v.parse().ok(),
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
/// so `contains(" word ")` matches whole words. A name of only symbols ("÷") keeps them, so it isn't equal to another one.
// shortcut: only splits off accents; letters like ø, ß, æ stay as they are, add a table if searches miss.
pub(crate) fn words(s: &str) -> String {
    use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
    if !s.contains(char::is_alphanumeric) {
        return with_symbols(s);
    }
    let s: String = s.nfd().filter(|c| !is_combining_mark(*c)).flat_map(char::to_lowercase).map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect();
    format!(" {} ", s.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Typographic punctuation in its plain form; tags often have the one where the source has the other. `library::same_symbols!` does the same.
fn plain_symbols(s: &str) -> String {
    s.replace('…', "...").replace(['‐', '‑', '‒', '–', '—', '―', '−'], "-").replace(['‘', '’'], "'").replace(['“', '”'], "\"")
}

/// Like `words`, but only brackets and spaces separate, so symbols stay.
pub(crate) fn with_symbols(s: &str) -> String {
    let s = plain_symbols(s).to_lowercase();
    format!(" {} ", s.split(|c: char| c.is_whitespace() || "()[]{}".contains(c)).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" "))
}

/// Whether `text` has `name` as whole words; a name of only symbols must stand on its own ("Ed Sheeran - ÷ (2017)"), and one that
/// also separates words in release titles must start the text or follow a dash ("Ed Sheeran - - (2023)").
pub(crate) fn mentions(text: &str, name: &str) -> bool {
    let text = if name.contains(char::is_alphanumeric) { words(text) } else { with_symbols(text) };
    let name = words(name);
    if ["-", "&", "+", "|", "/", "~", "_", ".", ",", ":", "*", "•", "·"].contains(&name.trim()) {
        return text.starts_with(&name) || text.contains(&format!(" -{name}"));
    }
    text.contains(&name)
}

/// A `formats` row: title keywords identify it, size limits are MB per file.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Format {
    pub id: i64,
    pub name: String,
    pub keywords: Vec<String>,
    pub min_mb: Option<i32>,
    pub max_mb: Option<i32>,
    pub fallback: bool,
}

/// Every format in match order, plus a profile's allowed format ids, best first.
#[derive(Debug, Default)]
pub struct Quality {
    pub formats: Vec<Format>,
    pub allowed: Vec<i64>,
    /// Upgrade albums until they have this format (or better); None = upgrades off.
    pub upgrade_until: Option<i64>,
}

impl Quality {
    /// First format (in match order) with a keyword in the title, else the fallback one.
    pub fn detect(&self, title: &str) -> Option<&Format> {
        let t = words(title);
        self.formats
            .iter()
            .find(|f| f.keywords.iter().map(|k| words(k)).any(|k| k.trim() != "" && t.contains(&k)))
            .or_else(|| self.formats.iter().find(|f| f.fallback))
    }

    /// Place of a format in the profile, 0 = best; formats the profile doesn't allow rank last.
    pub fn rank(&self, format: &Format) -> usize {
        self.allowed.iter().position(|id| *id == format.id).unwrap_or(self.allowed.len())
    }

    /// Rank of the "upgrade until" format: albums with a worse file get upgraded. None = upgrades off.
    pub fn cutoff(&self) -> Option<usize> {
        self.formats.iter().find(|f| Some(f.id) == self.upgrade_until).map(|f| self.rank(f))
    }

    /// Format of a library file, from its extension, bitrate (kbps) and bit depth, matched against the
    /// same keywords as release titles. None while the bitrate of a lossy file is unknown (not rescanned yet).
    pub fn file_format(&self, ext: &str, bitrate: Option<i32>, bit_depth: Option<i32>) -> Option<&Format> {
        let ext = ext.to_ascii_lowercase();
        let words = match ext.as_str() {
            "flac" | "wav" | "aiff" | "aif" | "ape" | "wv" | "alac" => match bit_depth {
                Some(b) if b > 16 => format!("{ext} lossless {b}bit"),
                _ => format!("{ext} lossless"),
            },
            "mp3" => match bitrate? {
                b if b >= 315 => "mp3 320".into(),
                // shortcut: V0 is told by its average bitrate; an unusual VBR rip may land in plain MP3 or here by mistake.
                220..=280 => "mp3 v0".into(),
                _ => "mp3".into(),
            },
            "m4a" | "aac" => "aac m4a".into(),
            "ogg" | "oga" => "ogg vorbis".into(),
            other => other.to_owned(),
        };
        self.detect(&words)
    }

    /// Checks the format's MB-per-file limits; unknown size or file count passes.
    // shortcut: Torznab `files` counts cover/log/cue files too, so MB per file reads a bit low; count audio files only if that misfires.
    pub fn size_check(f: &Format, r: &Release) -> Result<(), String> {
        let Some(n) = r.files.filter(|n| *n > 0 && r.size > 0) else { return Ok(()) };
        let mb = r.size as f64 / n as f64 / 1_000_000.0;
        match (f.min_mb, f.max_mb) {
            (Some(min), _) if mb < min as f64 => Err(format!("Too small for {}: {mb:.1} MB per file, min {min}", f.name)),
            (_, Some(max)) if mb > max as f64 => Err(format!("Too big for {}: {mb:.1} MB per file, max {max}", f.name)),
            _ => Ok(()),
        }
    }
}

/// Score of a result for one album, higher is better, or why it's rejected: the title must name
/// artist and album, someone must seed it, its format must be in the profile and within size limits.
/// Format position in the profile dominates, seeders (capped at 100) break ties.
pub fn score(r: &Release, artist: &str, album: &str, q: &Quality) -> Result<i32, String> {
    if !mentions(&r.title, artist) || !mentions(&r.title, album) {
        return Err("Title doesn't name artist and album".into());
    }
    if r.seeders == Some(0) {
        return Err("No seeders".into());
    }
    let f = q.detect(&r.title).ok_or("Unknown format")?;
    let pos = q.allowed.iter().position(|id| *id == f.id).ok_or_else(|| format!("{} isn't in the profile", f.name))?;
    Quality::size_check(f, r)?;
    Ok((q.allowed.len() - pos) as i32 * 100 + r.seeders.unwrap_or(0).min(100))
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
    /// The resource Prowlarr pushed through `/api/v1/indexer`; None for indexers added by hand.
    pub prowlarr: Option<String>,
    /// Tag ids; with any, only artists sharing one are searched for here.
    pub tags: Vec<i64>,
}

impl IndexerRow {
    pub async fn all(db: &sqlx::PgPool) -> sqlx::Result<Vec<Self>> {
        sqlx::query_as("SELECT i.*, ARRAY(SELECT tag_id FROM indexer_tags WHERE indexer_id = i.id ORDER BY tag_id) AS tags FROM indexers i ORDER BY i.id")
            .fetch_all(db)
            .await
    }

    /// For a Prowlarr feed: its base URL and enabled Prowlarr indexers as (id, name, picked).
    pub async fn sources(&self) -> anyhow::Result<Option<(String, Vec<(i64, String, bool)>)>> {
        // A pushed indexer is one Prowlarr indexer already, not a gateway to all of them.
        let Some(base) = prowlarr_base(&self.url).filter(|_| self.prowlarr.is_none()) else { return Ok(None) };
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
        super::Release { title: title.into(), link: "x".into(), size: 0, files: None, seeders, indexer: None }
    }

    fn fmt(id: i64, name: &str, keywords: &[&str], min_mb: Option<i32>, max_mb: Option<i32>) -> super::Format {
        super::Format { id, name: name.into(), keywords: keywords.iter().map(|k| k.to_string()).collect(), min_mb, max_mb, fallback: keywords.is_empty() }
    }

    /// FLAC, MP3 320, MP3 V0, MP3, Unlabeled; all allowed in that order unless `allowed` is given.
    fn q(allowed: &[i64]) -> super::Quality {
        let formats = vec![
            fmt(1, "FLAC", &["flac", "lossless"], None, None),
            fmt(2, "MP3 320", &["320"], None, None),
            fmt(3, "MP3 V0", &["v0"], None, None),
            fmt(4, "MP3", &["mp3"], None, None),
            fmt(5, "Unlabeled", &[], None, None),
        ];
        super::Quality { formats, allowed: if allowed.is_empty() { vec![1, 2, 3, 4, 5] } else { allowed.to_vec() }, upgrade_until: None }
    }

    fn all() -> super::Quality {
        q(&[])
    }

    #[test]
    fn profile_order_beats_seeders_and_drops_excluded() {
        let mp3 = q(&[2, 1]);
        assert_eq!(super::score(&rel("A - B [MP3 320]", Some(1)), "A", "B", &mp3), Ok(201));
        assert_eq!(super::score(&rel("A - B FLAC", Some(99)), "A", "B", &mp3), Ok(199));
        assert_eq!(super::score(&rel("A - B V0", Some(99)), "A", "B", &mp3), Err("MP3 V0 isn't in the profile".into()));
    }

    #[test]
    fn library_files_map_to_formats() {
        let q = all();
        let name = |ext, br, bd| q.file_format(ext, br, bd).map(|f| f.name.as_str());
        assert_eq!(name("FLAC", Some(900), Some(16)), Some("FLAC"));
        assert_eq!(name("mp3", Some(320), None), Some("MP3 320"));
        assert_eq!(name("mp3", Some(245), None), Some("MP3 V0"));
        assert_eq!(name("mp3", Some(192), None), Some("MP3"));
        assert_eq!(name("mp3", None, None), None); // not rescanned yet
        assert_eq!(name("opus", Some(128), None), Some("Unlabeled"));
        assert_eq!(q.rank(q.file_format("mp3", Some(192), None).unwrap()), 3);
    }

    #[test]
    fn size_limits_are_mb_per_file() {
        let mut q = all();
        q.formats[0].min_mb = Some(10);
        q.formats[0].max_mb = Some(100);
        let mut r = rel("A - B FLAC", Some(1));
        r.size = 300_000_000; // unknown file count: not checked
        assert!(super::score(&r, "A", "B", &q).is_ok());
        r.files = Some(10); // 30 MB per file
        assert!(super::score(&r, "A", "B", &q).is_ok());
        r.files = Some(60); // 5 MB per file
        assert!(super::score(&r, "A", "B", &q).unwrap_err().starts_with("Too small for FLAC"));
        r.files = Some(2); // 150 MB per file
        assert!(super::score(&r, "A", "B", &q).unwrap_err().starts_with("Too big for FLAC"));
    }

    #[test]
    fn score_ignores_accents_and_case() {
        let r = rel("BEYONCE - Renaissance [FLAC]", Some(10));
        assert_eq!(super::score(&r, "Beyoncé", "RENAISSANCE", &all()), Ok(510));
        let r = rel("Sigur Rós - Ágætis byrjun FLAC", Some(1));
        assert_eq!(super::score(&r, "Sigur Ros", "Agaetis Byrjun", &all()).ok(), None); // æ isn't split by NFD
        assert_eq!(super::score(&r, "Sigur Ros", "Ágætis byrjun", &all()), Ok(501));
    }

    #[test]
    fn symbol_names_match_only_themselves() {
        let r = rel("Ed Sheeran - ÷ (Deluxe) (2017) [FLAC]", Some(10));
        assert_eq!(super::score(&r, "Ed Sheeran", "÷", &all()), Ok(510));
        assert!(super::score(&r, "Ed Sheeran", "+", &all()).is_err());
        assert!(super::score(&r, "Ed Sheeran", "", &all()).is_err());
        assert!(super::score(&rel("!!! - Louden Up Now [FLAC]", Some(1)), "!!!", "Louden Up Now", &all()).is_ok());
        // Separators aren't names.
        for (title, album) in [
            ("Ed Sheeran - Divide (2017) [FLAC]", "-"),
            ("Ed Sheeran – Divide [FLAC]", "−"),
            ("Ed Sheeran - Divide + Live & More [FLAC]", "+"),
            ("Ed Sheeran - Divide + Live & More [FLAC]", "&"),
        ] {
            assert!(super::score(&rel(title, Some(1)), "Ed Sheeran", album, &all()).is_err(), "{title}: {album}");
        }
        for (title, album) in [("Ed Sheeran - - (2023) [FLAC]", "−"), ("Ed Sheeran - + (2011) [FLAC]", "+")] {
            assert!(super::score(&rel(title, Some(1)), "Ed Sheeran", album, &all()).is_ok(), "{title}: {album}");
        }
        assert_eq!(super::words("÷"), super::words(" ÷ "));
        assert_ne!(super::words("÷"), super::words("+"));
        assert_eq!(super::words("…"), super::words("..."));
        assert_eq!(super::words("−"), super::words("-"));
        assert_eq!(super::words("(What's the Story)"), " what s the story ");
    }

    #[test]
    fn rank_prefers_format_then_seeders_and_drops_misses() {
        let results = vec![
            rel("Daft Punk - Discovery (2001) [MP3 320]", Some(90)),
            rel("Daft.Punk-Discovery-2001-FLAC", Some(5)),
            rel("Daft Punk - Discovery [FLAC 24bit]", Some(50)),
            rel("Daft Punk - Homework [FLAC]", Some(500)), // wrong album
            rel("Daft Punk - Discovery MP3", Some(0)),     // no seeders
            rel("Daft Punk - Discovery Deluxe", None),     // unknown format
            rel("Daft Punkers - Discovery FLAC", Some(9)), // artist only as part of a word
        ];
        let mut titles: Vec<_> = results.into_iter().filter_map(|r| Some((super::score(&r, "Daft Punk", "Discovery", &all()).ok()?, r.title))).collect();
        titles.sort_by_key(|(s, _)| std::cmp::Reverse(*s));
        assert_eq!(
            titles,
            [
                (550, "Daft Punk - Discovery [FLAC 24bit]".to_string()),
                (505, "Daft.Punk-Discovery-2001-FLAC".to_string()),
                (490, "Daft Punk - Discovery (2001) [MP3 320]".to_string()),
                (100, "Daft Punk - Discovery Deluxe".to_string()),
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
