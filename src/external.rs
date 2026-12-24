//! Torrents added to qBittorrent outside Zuppa: the user picks the album, then they are imported like Zuppa's own.
use anyhow::Context;
use askama::Template;
use axum::{
    Form, Router,
    extract::{Path, Query, State},
    response::{IntoResponse, Response},
    routing::get,
};
use sqlx::PgPool;
use std::{cmp::Reverse, path::PathBuf};

use crate::{
    AppError, AppState,
    auth::User,
    downloads,
    library::{self, Tags},
    render,
    sources::{
        Client, ClientRow,
        qbittorrent::{Qbit, Torrent, link_rows},
        torrent_rows,
        torznab::{mentions, with_symbols, words},
    },
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/downloads/external", get(page))
        .route("/downloads/external/{client}/{hash}", get(pick).post(import))
        .route("/downloads/external/{client}/{hash}/albums", get(albums))
}

/// Escaped, as errors can hold names and paths from outside.
#[derive(Template)]
#[template(source = r#"<div class="notification is-danger" role="alert">{{ error }}</div>"#, ext = "html")]
struct ErrorNote {
    error: String,
}

#[derive(Template)]
#[template(path = "external.html")]
struct ExternalPage {
    user: Option<User>,
    /// (client id, torrent)
    torrents: Vec<(i64, Torrent)>,
    errors: Vec<String>,
}

async fn page(user: User, State(s): State<AppState>) -> Result<Response, AppError> {
    let (torrents, errors) = all(&s.db).await?;
    render(ExternalPage { user: Some(user), torrents, errors })
}

/// Every enabled qBittorrent's external torrents as (client id, torrent), and problems to show.
async fn all(db: &PgPool) -> anyhow::Result<(Vec<(i64, Torrent)>, Vec<String>)> {
    let (mut torrents, mut errors) = (Vec::new(), Vec::new());
    let clients: Vec<_> = ClientRow::enabled(db).await?.into_iter().filter(ClientRow::takes_torrents).collect();
    if clients.is_empty() {
        errors.push("No qBittorrent is set up; add one under Download clients.".into());
    }
    for c in clients {
        match untracked(db, &c).await {
            Ok((_, found)) => torrents.extend(found.into_iter().map(|t| (c.id, t))),
            Err(e) => errors.push(format!("{}: {e:#}", c.name)),
        }
    }
    Ok((torrents, errors))
}

/// External torrents for MCP, 50 at a time from `offset`.
pub(crate) async fn overview(db: &PgPool, offset: usize) -> anyhow::Result<serde_json::Value> {
    let (torrents, errors) = all(db).await?;
    let page: Vec<_> = torrents
        .iter()
        .skip(offset)
        .take(50)
        .map(|(client, t)| {
            serde_json::json!({ "client_id": client, "client": t.client, "hash": t.hash, "name": t.name, "size": downloads::human_bytes(t.size),
                                "status": t.status(), "progress_percent": t.percent() })
        })
        .collect();
    Ok(serde_json::json!({ "found": torrents.len(), "torrents": page, "errors": errors }))
}

/// Albums an external torrent looks like, best first, for MCP.
pub(crate) async fn suggestions(db: &PgPool, client: i64, hash: &str) -> anyhow::Result<serde_json::Value> {
    let (_, t) = find(db, client, hash).await?;
    Ok(suggest_for(t, every_album(db).await?)
        .await?
        .iter()
        .map(|a| serde_json::json!({ "album_id": a.id, "artist": a.artist, "title": a.title, "year": a.year, "has_files": a.has_files }))
        .collect())
}

/// The client's torrents without the `zuppa` tag, and those with it but no download: its row can be gone while the client
/// couldn't be reached to take the tag off.
async fn untracked(db: &PgPool, c: &ClientRow) -> anyhow::Result<(Qbit, Vec<Torrent>)> {
    let Client::Qbit(q) = c.connect().await? else { anyhow::bail!("{} is not a qBittorrent", c.name) };
    // Torrents first: a grab saves its row before the torrent is added.
    let mut torrents = q.all().await?;
    link_rows(&mut torrents, &torrent_rows(db, c.id).await?);
    torrents.retain_mut(|t| {
        t.client = c.name.clone();
        !t.listed() || t.download_id.is_none()
    });
    Ok((q, torrents))
}

async fn find(db: &PgPool, client: i64, hash: &str) -> anyhow::Result<(Qbit, Torrent)> {
    let c = ClientRow::enabled(db).await?.into_iter().find(|c| c.id == client).context("This download client is gone or disabled.")?;
    let (q, torrents) = untracked(db, &c).await?;
    let t = torrents.into_iter().find(|t| t.hash == hash).context("This torrent is gone, or already on the Downloads page.")?;
    Ok((q, t))
}

#[derive(Template)]
#[template(path = "external_album.html")]
struct PickPage {
    user: Option<User>,
    client: i64,
    hash: String,
    name: String,
    done: bool,
    /// The finished torrent's folder when Zuppa can't see it, so importing would fail.
    unseen: Option<String>,
    error: String,
}

async fn pick(user: User, State(s): State<AppState>, Path((client, hash)): Path<(i64, String)>) -> Result<Response, AppError> {
    let mut page = PickPage { user: Some(user), client, hash, name: String::new(), done: false, unseen: None, error: String::new() };
    match find(&s.db, client, &page.hash).await {
        Ok((_, t)) => {
            page.done = t.done();
            page.unseen = (t.done() && !std::path::Path::new(&t.content_path).exists()).then_some(t.content_path);
            page.name = t.name;
        }
        Err(e) => page.error = format!("{e:#}"),
    }
    render(page)
}

#[derive(sqlx::FromRow, Clone)]
pub(crate) struct Album {
    pub(crate) id: i64,
    pub(crate) mbid: String,
    pub(crate) title: String,
    pub(crate) artist_id: i64,
    pub(crate) artist: String,
    /// Often the Latin spelling of a name in another script.
    pub(crate) sort_name: String,
    pub(crate) aliases: Vec<String>,
    pub(crate) year: String,
    pub(crate) has_files: bool,
}

#[derive(serde::Deserialize)]
struct AlbumQuery {
    #[serde(default)]
    q: String,
}

#[derive(Template)]
#[template(path = "external_albums.html")]
struct AlbumList {
    client: i64,
    hash: String,
    q: String,
    albums: Vec<Album>,
}

pub(crate) async fn every_album(db: &PgPool) -> Result<Vec<Album>, sqlx::Error> {
    sqlx::query_as(
        "SELECT r.id, r.mbid::text AS mbid, r.title, a.id AS artist_id, a.name AS artist, a.sort_name, a.aliases, left(r.first_release_date, 4) AS year,
                EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id) AS has_files
         FROM release_groups r JOIN artists a ON a.id = r.artist_id ORDER BY a.name, r.first_release_date, r.title",
    )
    .fetch_all(db)
    .await
}

async fn suggest_for(t: Torrent, albums: Vec<Album>) -> anyhow::Result<Vec<Album>> {
    let tags = if t.done() { sample_tags(t.content_path).await? } else { Vec::new() };
    Ok(suggest(&t.name, &tags, albums))
}

/// htmx fragment: albums matching the search, or suggestions for the torrent when it's empty.
async fn albums(_: User, State(s): State<AppState>, Path((client, hash)): Path<(i64, String)>, Query(f): Query<AlbumQuery>) -> Result<Response, AppError> {
    let all = every_album(&s.db).await?;
    let q = f.q.trim().to_owned();
    let albums = if q.is_empty() {
        match find(&s.db, client, &hash).await {
            Ok((_, t)) => suggest_for(t, all).await?,
            Err(e) => return render(ErrorNote { error: format!("{e:#}") }),
        }
    } else {
        search(&q, all)
    };
    render(AlbumList { client, hash, q, albums })
}

/// The first 30 albums whose artist (name, sort name or aliases) and title contain every word of `q`.
pub(crate) fn search(q: &str, albums: Vec<Album>) -> Vec<Album> {
    let wanted = words(q);
    albums
        .into_iter()
        .filter(|a| {
            let names = format!("{} {} {} {}", a.artist, a.sort_name, a.aliases.join(" "), a.title);
            // The names with their symbols too, to find a title of only symbols.
            let text = words(&names) + &with_symbols(&names);
            wanted.split_whitespace().all(|w| text.contains(w))
        })
        .take(30)
        .collect()
}

/// Tags of the torrent's first files; none when Zuppa can't read them.
async fn sample_tags(content_path: String) -> anyhow::Result<Vec<Tags>> {
    Ok(tokio::task::spawn_blocking(move || {
        let src = PathBuf::from(content_path);
        if src.is_file() {
            return vec![library::read_tags(&src)];
        }
        let mut files = Vec::new();
        let _ = library::walk(&src, &mut files);
        files.sort();
        // Enough to name the album; a discography could have thousands.
        files.iter().take(20).map(|(p, ..)| library::read_tags(p.as_ref())).collect()
    })
    .await?)
}

/// Albums the torrent or upload looks like, best first: those its files are tagged as, then those its name mentions with their artist.
pub(crate) fn suggest(name: &str, tags: &[Tags], albums: Vec<Album>) -> Vec<Album> {
    let mut found: Vec<_> = albums
        .into_iter()
        .filter_map(|a| {
            let artist = words(&a.artist);
            let tagged =
                tags.iter().any(|t| downloads::belongs(t, &a.title, &a.mbid) && [&t.album_artist, &t.artist].into_iter().flatten().any(|x| words(x) == artist));
            let title = words(&a.title);
            // The longest title is the most specific: "Weezer - Pinkerton" also mentions the album "Weezer".
            (tagged || mentions(name, &a.title) && mentions(name, &a.artist)).then_some((Reverse((tagged, title.len())), a))
        })
        .collect();
    found.sort_by_key(|(rank, _)| *rank);
    found.into_iter().take(10).map(|(_, a)| a).collect()
}

#[derive(serde::Deserialize)]
struct ImportForm {
    album: i64,
}

async fn import(_: User, State(s): State<AppState>, Path((client, hash)): Path<(i64, String)>, Form(f): Form<ImportForm>) -> Result<Response, AppError> {
    // Spawned so that leaving the page can't stop it halfway.
    match tokio::spawn(async move { take_over(&s.db, client, &hash, f.album).await }).await? {
        Ok(to) => Ok([("HX-Redirect", to)].into_response()),
        Err(e) => {
            tracing::warn!("importing an external torrent: {e:#}");
            render(ErrorNote { error: format!("{e:#}") })
        }
    }
}

/// Makes the torrent a download of `album` and, when finished, imports it now. Returns the page to show next.
async fn take_over(db: &PgPool, client: i64, hash: &str, album: i64) -> anyhow::Result<String> {
    let (id, t) = track(db, client, hash, album).await?;
    if t.done() {
        downloads::finish(db, id, &t.content_path, false, &[]).await?;
        let state: String = sqlx::query_scalar("SELECT state FROM downloads WHERE id = $1").bind(id).fetch_one(db).await?;
        if state == "review" {
            return Ok(format!("/downloads/{id}/import"));
        }
    }
    Ok("/downloads".into())
}

/// Makes the torrent a download of `album`, without importing it. One still downloading is imported when it finishes, like any other.
pub(crate) async fn track(db: &PgPool, client: i64, hash: &str, album: i64) -> anyhow::Result<(i64, Torrent)> {
    // One at a time, or a double click would track the torrent twice.
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _lock = LOCK.lock().await;
    let (q, t) = find(db, client, hash).await?;
    // A finished one starts as 'review' so the regular check doesn't import it at the same time.
    let state = if t.done() { "review" } else { "downloading" };
    let id: i64 = sqlx::query_scalar("INSERT INTO downloads (release_group_id, title, client_id, state, hash) VALUES ($1, $2, $3, $4, $5) RETURNING id")
        .bind(album)
        .bind(&t.name)
        .bind(client)
        .bind(state)
        .bind(t.info_hash())
        .fetch_one(db)
        .await?;
    if let Err(e) = q.adopt(&t).await {
        sqlx::query("DELETE FROM downloads WHERE id = $1").bind(id).execute(db).await?;
        return Err(e.context("Could not tag the torrent in qBittorrent"));
    }
    Ok((id, t))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(id: i64, artist: &str, title: &str) -> Album {
        Album {
            id,
            mbid: format!("mbid-{id}"),
            title: title.into(),
            artist_id: id,
            artist: artist.into(),
            sort_name: artist.into(),
            aliases: Vec::new(),
            year: String::new(),
            has_files: false,
        }
    }

    #[test]
    fn suggests_by_tags_then_name() {
        let all = || {
            vec![
                album(1, "Weezer", "Weezer"),
                album(2, "Weezer", "Pinkerton"),
                album(3, "Björk", "Post"),
                album(4, "Other", "Pinkerton"),
                album(5, "Weezer", "???"),
            ]
        };
        let ids = |name: &str, tags: &[Tags]| suggest(name, tags, all()).iter().map(|a| a.id).collect::<Vec<_>>();
        assert_eq!(ids("Weezer - Pinkerton (1996) [FLAC]", &[]), [2, 1]);
        assert_eq!(ids("Bjork.Post.1995.MP3", &[]), [3]);
        assert_eq!(ids("Posters by Bjork", &[]), [] as [i64; 0]);
        let tag = |artist: &str, album: &str| Tags { artist: Some(artist.into()), album: Some(album.into()), ..Default::default() };
        // Tags win over the name, and the artist must match too.
        assert_eq!(ids("Weezer - Pinkerton", &[tag("Bjork", "post")]), [3, 2, 1]);
        assert_eq!(ids("rip", &[tag("Weezer", "Pinkerton")]), [2]);
    }

    #[test]
    fn finds_titles_of_only_symbols() {
        let all = || vec![album(1, "Ed Sheeran", "+"), album(2, "Ed Sheeran", "÷"), album(3, "Ed Sheeran", "…")];
        let ids = |a: Vec<Album>| a.iter().map(|a| a.id).collect::<Vec<_>>();
        assert_eq!(ids(search("÷", all())), [2]);
        assert_eq!(ids(search("…", all())), [3]);
        assert_eq!(ids(search("...", all())), [3]);
        assert_eq!(ids(search("ed sheeran", all())), [1, 2, 3]);
        assert_eq!(ids(suggest("Ed Sheeran - ÷ (2017)", &[], all())), [2]);
        let tags = Tags { artist: Some("Ed Sheeran".into()), album: Some("÷".into()), ..Default::default() };
        assert_eq!(ids(suggest("rip", &[tags], all())), [2]);
    }

    #[test]
    fn search_reads_the_sort_name_and_aliases() {
        let hormone = Album {
            sort_name: "MAXIMUM THE HORMONE".into(), aliases: vec!["MTH".into()], ..album(1, "マキシマム ザ ホルモン", "ぶっ生き返す")
        };
        let ids = |q: &str| search(q, vec![hormone.clone(), album(2, "Weezer", "Pinkerton")]).iter().map(|a| a.id).collect::<Vec<_>>();
        assert_eq!(ids("maximum hormone"), [1]);
        assert_eq!(ids("mth"), [1]);
        assert_eq!(ids("ホルモン ぶっ生き"), [1]);
        assert_eq!(ids("maximum pinkerton"), [] as [i64; 0]);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn lists_tagged_torrents_without_a_download(db: PgPool) {
        use axum::routing::post;
        let torrent = |hash: &str, tags: &str| serde_json::json!({ "name": hash, "progress": 1.0, "size": 0, "state": "stalledUP", "dlspeed": 0, "eta": 0, "tags": tags, "content_path": "", "hash": hash });
        let held = serde_json::json!([torrent("tracked", "zuppa"), torrent("orphan", "zuppa"), torrent("mine", "")]).to_string();
        let app = Router::new().route("/api/v2/auth/login", post(|| async { "Ok." })).route("/api/v2/torrents/info", get(move || async move { held }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        sqlx::query("INSERT INTO download_clients (kind, name, url) VALUES ('qbittorrent', 'Q', $1)").bind(&url).execute(&db).await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO artists (id, mbid, name, sort_name) VALUES (1, gen_random_uuid(), 'A', 'A');
             INSERT INTO release_groups (id, artist_id, mbid, title) VALUES (1, 1, gen_random_uuid(), 'B');
             INSERT INTO downloads (release_group_id, title, client_id, hash) SELECT 1, 't', id, 'tracked' FROM download_clients;",
        )
        .execute(&db)
        .await
        .unwrap();
        let (found, errors) = super::all(&db).await.unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(found.iter().map(|(_, t)| t.name.as_str()).collect::<Vec<_>>(), ["orphan", "mine"]);
    }

    #[test]
    fn listed_by_the_zuppa_tag() {
        let t = |tags: &str| -> Torrent {
            serde_json::from_value(
                serde_json::json!({ "name": "", "progress": 1.0, "size": 0, "state": "stalledUP", "dlspeed": 0, "eta": 0, "tags": tags, "content_path": "" }),
            )
            .unwrap()
        };
        assert!(t("mine, zuppa, zuppa:7").listed());
        assert!(t("zuppa").listed());
        assert!(!t("mine, zuppa-old").listed());
        assert!(!t("").listed());
    }
}
