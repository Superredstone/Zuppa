//! MusicBrainz web service v2: artist search/lookup and release-group browse.
use anyhow::Context;
use serde::{Deserialize, de::DeserializeOwned};
use std::{collections::HashMap, sync::LazyLock, time::Duration};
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

#[derive(Deserialize, Clone)]
pub struct Artist {
    pub id: String,
    pub name: String,
    #[serde(rename = "sort-name")]
    pub sort_name: String,
    #[serde(default)]
    pub disambiguation: String,
    pub country: Option<String>,
    /// Other spellings and short names.
    #[serde(default, deserialize_with = "alias_names")]
    pub aliases: Vec<String>,
    /// Thumbnail URL when the source has one (SkyHook); MusicBrainz falls back to `/artists/photo/{id}`.
    #[serde(skip)]
    pub image: Option<String>,
}

fn alias_names<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    struct Alias {
        name: String,
    }
    Ok(Option::<Vec<Alias>>::deserialize(d)?.unwrap_or_default().into_iter().map(|a| a.name).collect())
}

#[derive(Deserialize)]
pub struct ReleaseGroup {
    pub id: String,
    pub title: String,
    #[serde(rename = "primary-type")]
    pub primary_type: Option<String>,
    #[serde(rename = "first-release-date", default)]
    pub first_release_date: String,
    #[serde(rename = "secondary-types", default)]
    pub secondary_types: Vec<String>,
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

/// An album search hit with its (first credited) artist.
pub struct AlbumHit {
    pub id: String,
    pub title: String,
    pub primary_type: String,
    pub date: String,
    pub artist_id: String,
    pub artist: String,
}

#[derive(Deserialize)]
struct Hit {
    #[serde(flatten)]
    g: ReleaseGroup,
    #[serde(rename = "artist-credit", default)]
    credit: Vec<Credit>,
}

#[derive(Deserialize)]
struct Credit {
    artist: Named,
}

#[derive(Deserialize)]
struct Named {
    id: String,
    name: String,
}

impl Hit {
    fn album(self) -> Option<AlbumHit> {
        let a = self.credit.into_iter().next()?.artist;
        Some(AlbumHit {
            id: self.g.id,
            title: self.g.title,
            primary_type: self.g.primary_type.unwrap_or_default(),
            date: self.g.first_release_date,
            artist_id: a.id,
            artist: a.name,
        })
    }
}

/// Official albums, EPs and singles whose title matches.
pub async fn search_albums(q: &str) -> anyhow::Result<Vec<AlbumHit>> {
    #[derive(Deserialize)]
    struct Res {
        #[serde(rename = "release-groups")]
        groups: Vec<Hit>,
    }
    let query = format!("releasegroup:({q}) AND (primarytype:album OR primarytype:ep OR primarytype:single) AND status:official");
    let res: Res = get("release-group", &[("query", &query), ("limit", "15")]).await?;
    Ok(res.groups.into_iter().filter_map(Hit::album).collect())
}

pub async fn album(mbid: &uuid::Uuid) -> anyhow::Result<Option<AlbumHit>> {
    Ok(get::<Hit>(&format!("release-group/{mbid}"), &[("inc", "artist-credits")]).await?.album())
}

/// One release group's first release date ("" if MusicBrainz has none).
pub async fn release_group_date(mbid: &uuid::Uuid) -> anyhow::Result<String> {
    Ok(get::<ReleaseGroup>(&format!("release-group/{mbid}"), &[]).await?.first_release_date)
}

pub async fn artist(mbid: &uuid::Uuid) -> anyhow::Result<Artist> {
    get(&format!("artist/{mbid}"), &[("inc", "aliases")]).await
}

pub async fn artist_links(mbid: &uuid::Uuid) -> anyhow::Result<Vec<String>> {
    #[derive(Deserialize)]
    struct Res {
        relations: Vec<Relation>,
    }
    #[derive(Deserialize)]
    struct Relation {
        url: Link,
    }
    let res: Res = get(&format!("artist/{mbid}"), &[("inc", "url-rels")]).await?;
    Ok(res.relations.into_iter().map(|r| r.url.resource).collect())
}

#[derive(Deserialize)]
struct Links {
    urls: Vec<Link>,
}

#[derive(Deserialize)]
struct Link {
    resource: String,
    #[serde(default)]
    relations: Vec<LinkRelation>,
}

#[derive(Deserialize)]
struct LinkRelation {
    artist: Option<LinkedArtist>,
}

#[derive(Deserialize)]
struct LinkedArtist {
    id: uuid::Uuid,
    name: String,
}

impl Links {
    fn artists(self) -> HashMap<String, (uuid::Uuid, String)> {
        self.urls.into_iter().filter_map(|l| Some((l.resource, l.relations.into_iter().find_map(|r| r.artist).map(|a| (a.id, a.name))?))).collect()
    }
}

/// The artist each of these web links (at most 100) belongs to; links MusicBrainz doesn't have are left out.
pub async fn artists_by_link(links: &[String]) -> anyhow::Result<HashMap<String, (uuid::Uuid, String)>> {
    if links.is_empty() {
        return Ok(HashMap::new());
    }
    let mut query = vec![("inc", "artist-rels")];
    query.extend(links.iter().map(|l| ("resource", l.as_str())));
    // One link alone gets another form of answer, and a 404 when unknown.
    if links.len() == 1 {
        query.push(("resource", "https://musicbrainz.org/"));
    }
    // MusicBrainz is often too busy for this one, and answers a moment later.
    let mut found = get::<Links>("url", &query).await;
    for _ in 0..2 {
        if found.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        found = get("url", &query).await;
    }
    // Without the address: with every link in it, it would fill the log.
    let found = found.map_err(|e| e.downcast::<reqwest::Error>().map_or_else(|e| e, |e| e.without_url().into()));
    Ok(found.context("Looking up links on MusicBrainz")?.artists())
}

/// Official albums, EPs and singles of an artist (no bootleg-only groups), all pages.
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
            &[("artist", &artist), ("type", "album|ep|single"), ("release-group-status", "website-default"), ("limit", "100"), ("offset", &offset)],
        )
        .await?;
        let done = page.items.is_empty();
        all.extend(page.items);
        if done || all.len() >= page.count {
            return Ok(all);
        }
    }
}

/// Artist photo URL: the Wikidata item with this MusicBrainz ID (P434), its image (P18) on Commons.
/// Skips MusicBrainz so images don't queue behind its 1 req/s limit.
pub async fn artist_image(mbid: &uuid::Uuid, width: u32) -> anyhow::Result<Option<String>> {
    let search: serde_json::Value = HTTP
        .get("https://www.wikidata.org/w/api.php")
        .query(&[("action", "query"), ("list", "search"), ("format", "json"), ("srsearch", &format!("haswbstatement:P434={mbid}"))])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let Some(qid) = search["query"]["search"][0]["title"].as_str().map(str::to_owned) else {
        return Ok(None);
    };
    let entity: serde_json::Value =
        HTTP.get(format!("https://www.wikidata.org/wiki/Special:EntityData/{qid}.json")).send().await?.error_for_status()?.json().await?;
    Ok(entity["entities"][&qid]["claims"]["P18"][0]["mainsnak"]["datavalue"]["value"].as_str().map(|file| {
        let mut u = reqwest::Url::parse(&format!("https://commons.wikimedia.org/wiki/Special:FilePath/?width={width}")).unwrap();
        u.path_segments_mut().unwrap().pop().push(&file.replace(' ', "_"));
        u.to_string()
    }))
}

#[derive(sqlx::FromRow)]
pub struct Track {
    pub disc: i32,
    pub position: i32,
    pub title: String,
    pub recording_id: String,
    pub length_ms: Option<i32>,
    /// The disc's medium format ("CD", "12\" Vinyl"), when MusicBrainz knows it.
    pub format: Option<String>,
}

/// Tracklist of a release group, taken from its earliest official release.
pub async fn tracklist(release_group: &str) -> anyhow::Result<Vec<Track>> {
    #[derive(Deserialize)]
    struct Res {
        releases: Vec<Release>,
    }
    #[derive(Deserialize)]
    struct Release {
        #[serde(default)]
        date: String,
        media: Vec<Medium>,
    }
    #[derive(Deserialize)]
    struct Medium {
        position: i32,
        #[serde(default)]
        format: Option<String>,
        #[serde(default)]
        tracks: Vec<RTrack>,
    }
    #[derive(Deserialize)]
    struct RTrack {
        position: i32,
        title: String,
        #[serde(default)]
        length: Option<i32>,
        recording: Rec,
    }
    #[derive(Deserialize)]
    struct Rec {
        id: String,
    }
    let res: Res = get("release", &[("release-group", release_group), ("status", "official"), ("inc", "recordings"), ("limit", "25")]).await?;
    let Some(r) = res.releases.into_iter().min_by_key(|r| (r.date.is_empty(), r.date.clone())) else {
        return Ok(Vec::new());
    };
    Ok(r.media
        .into_iter()
        .flat_map(|m| {
            let format = m.format;
            m.tracks.into_iter().map(move |t| Track {
                disc: m.position,
                position: t.position,
                title: t.title,
                recording_id: t.recording.id,
                length_ms: t.length,
                format: format.clone(),
            })
        })
        .collect())
}

/// A release of a release group that has a front cover on the Cover Art Archive.
pub struct CoverRelease {
    pub id: String,
    pub title: String,
    pub date: String,
    pub country: String,
}

/// Releases of the group with front art, oldest first (up to 100).
pub async fn cover_releases(release_group: &str) -> anyhow::Result<Vec<CoverRelease>> {
    #[derive(Deserialize)]
    struct Res {
        releases: Vec<R>,
    }
    #[derive(Deserialize)]
    struct R {
        id: String,
        title: String,
        #[serde(default)]
        date: String,
        #[serde(default)]
        country: Option<String>,
        #[serde(rename = "cover-art-archive")]
        caa: Caa,
    }
    #[derive(Deserialize)]
    struct Caa {
        front: bool,
    }
    let res: Res = get("release", &[("release-group", release_group), ("limit", "100")]).await?;
    let mut out: Vec<CoverRelease> = res
        .releases
        .into_iter()
        .filter(|r| r.caa.front)
        .map(|r| CoverRelease { id: r.id, title: r.title, date: r.date, country: r.country.unwrap_or_default() })
        .collect();
    out.sort_by_key(|r| (r.date.is_empty(), r.date.clone()));
    Ok(out)
}

/// Downloads an image; `None` when the source answers 404.
pub async fn download(url: &str) -> anyhow::Result<Option<(Vec<u8>, String)>> {
    let res = HTTP.get(url).send().await?;
    if res.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let res = res.error_for_status()?;
    let ct = res.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("image/jpeg").to_owned();
    Ok(Some((res.bytes().await?.to_vec(), ct)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_artists_of_links() {
        let json = r#"{"urls":[
            {"resource":"https://www.deezer.com/artist/415","relations":[{"type":"free streaming","artist":{"id":"5b11f4ce-a62d-471e-81fc-a69a8278c7da","name":"Nirvana"}}]},
            {"resource":"https://www.deezer.com/artist/1","relations":[]}],"url-offset":0,"url-count":2}"#;
        let found = serde_json::from_str::<Links>(json).unwrap().artists();
        assert_eq!(found.len(), 1);
        assert_eq!(found["https://www.deezer.com/artist/415"].1, "Nirvana");
    }

    #[test]
    fn reads_alias_names() {
        let aliases = |json: &str| serde_json::from_str::<Artist>(&format!(r#"{{"id":"1","name":"A","sort-name":"A"{json}}}"#)).unwrap().aliases;
        assert_eq!(aliases(r#","aliases":[{"name":"MTH","type":null,"locale":"ja"},{"name":"Hormone"}]"#), ["MTH", "Hormone"]);
        assert!(aliases("").is_empty() && aliases(r#","aliases":null"#).is_empty());
    }
}
