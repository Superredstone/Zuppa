//! YouTube Music through the `yt-dlp` program: album search, and downloads of an album or of one song.
//! Zuppa runs the downloads itself, one at a time; `<first root folder>/.zuppa-upgrades/ytdlp/<download id>/` holds
//! a finished one until it is imported, and `<download id>.part/` one that isn't finished.
use anyhow::{Context, bail, ensure};
use serde::Deserialize;
use sqlx::PgPool;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Mutex,
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

use super::{qbittorrent::Torrent, torznab::Release};
use crate::library;

/// Albums of a search that are looked at more closely; each one is another request to YouTube.
const RESULTS: usize = 3;
/// Bytes per second of the AAC audio YouTube has (about 130 kbps), to tell sizes before downloading.
const BYTES_PER_SEC: f64 = 16_200.0;
/// A lookup that takes longer is given up.
const LOOKUP: Duration = Duration::from_secs(60);
/// A download that says nothing for this long is given up.
const STALLED: Duration = Duration::from_secs(300);

/// What a YouTube link points to. Its IDs are checked, so they are safe in an address and on a command line.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    /// Playlist (`OLAK5uy_…`) or page (`MPREb_…`) of an album.
    Album(String),
    Song(String),
}

/// A download: what to get and, for a song, its (disc, track) on the album.
#[derive(Debug, Clone, PartialEq)]
pub enum Pick {
    Album(String),
    Song(String, i32, i32),
}

fn plain(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn song_id(id: &str) -> bool {
    id.len() == 11 && plain(id)
}

/// Only album IDs: other playlists have no album to import them as.
fn album_id(id: &str) -> bool {
    plain(id) && (id.starts_with("OLAK5uy_") || id.starts_with("MPREb_"))
}

/// Reads a link the user pasted. One that names a song and a playlist is about the song.
pub fn read_url(url: &str) -> Result<Target, &'static str> {
    const OTHER: &str = "This is not a YouTube or YouTube Music link.";
    let url = url.trim();
    let full = if url.contains("://") { url.to_owned() } else { format!("https://{url}") };
    let u = reqwest::Url::parse(&full).ok().filter(|u| matches!(u.scheme(), "http" | "https")).ok_or(OTHER)?;
    let param = |k: &str| u.query_pairs().find(|(n, _)| n == k).map(|(_, v)| v.into_owned());
    let mut path = u.path_segments().into_iter().flatten();
    let (first, second) = (path.next().unwrap_or_default(), path.next().unwrap_or_default());
    let song = match u.host_str().unwrap_or_default() {
        "youtu.be" => Some(first.to_owned()),
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" => match first {
            "watch" => param("v"),
            "shorts" | "live" | "embed" => Some(second.to_owned()),
            _ => None,
        },
        _ => return Err(OTHER),
    };
    if let Some(id) = song {
        return if song_id(&id) { Ok(Target::Song(id)) } else { Err("This link has no valid song in it; copy it again.") };
    }
    let album = if first == "browse" { Some(second.to_owned()) } else { param("list") };
    match album {
        Some(id) if album_id(&id) => Ok(Target::Album(id)),
        Some(_) => Err("Only links to a song or an album work, not to other playlists. Open the album on YouTube Music and copy its link."),
        None => Err("This link is neither a song nor an album."),
    }
}

pub fn album_link(client_id: i64, id: &str) -> String {
    format!("ytdlp:{client_id}:album:{id}")
}

pub fn song_link(client_id: i64, id: &str, disc: i32, track: i32) -> String {
    format!("ytdlp:{client_id}:song:{id}:{disc}:{track}")
}

/// (client id, what to download) from `album_link` or `song_link`.
pub fn parse_link(link: &str) -> Option<(i64, Pick)> {
    let parts: Vec<&str> = link.strip_prefix("ytdlp:")?.split(':').collect();
    let pick = match parts[1..] {
        ["album", id] if album_id(id) => Pick::Album(id.to_owned()),
        ["song", id, disc, track] if song_id(id) => Pick::Song(id.to_owned(), disc.parse().ok()?, track.parse().ok()?),
        _ => return None,
    };
    Some((parts[0].parse().ok()?, pick))
}

/// (disc, track) of a download that is one song to put next to the album's files.
pub fn single_song(link: &str) -> Option<(i32, i32)> {
    match parse_link(link)?.1 {
        Pick::Song(_, disc, track) => Some((disc, track)),
        Pick::Album(_) => None,
    }
}

fn command(args: &[&str]) -> tokio::process::Command {
    #[cfg(not(test))]
    let program = "yt-dlp";
    #[cfg(test)]
    let program = tests::fake_program();
    let mut c = tokio::process::Command::new(program);
    c.args(["--ignore-config", "--no-warnings", "--socket-timeout", "30"]).args(args);
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    c
}

fn not_started(e: std::io::Error) -> anyhow::Error {
    if e.kind() == std::io::ErrorKind::NotFound { anyhow::anyhow!("yt-dlp is not installed") } else { anyhow::Error::from(e).context("starting yt-dlp") }
}

/// yt-dlp's own words for what went wrong: "ERROR: [youtube] <id>: This video is unavailable" → from the ID on.
fn reason(stderr: &str) -> String {
    let line = stderr.lines().rev().find(|l| l.starts_with("ERROR:")).or(stderr.lines().last()).unwrap_or("it gave no reason");
    let line = line.trim_start_matches("ERROR:").trim();
    let line = line.split_once("] ").filter(|_| line.starts_with('[')).map_or(line, |(_, l)| l);
    line.chars().take(300).collect()
}

async fn lookup(args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let out = tokio::time::timeout(LOOKUP, command(args).output()).await.context("YouTube took too long to answer")?.map_err(not_started)?;
    ensure!(out.status.success(), "yt-dlp: {}", reason(&String::from_utf8_lossy(&out.stderr)));
    Ok(out.stdout)
}

pub async fn version() -> anyhow::Result<String> {
    Ok(String::from_utf8_lossy(&lookup(&["--version"]).await?).trim().to_owned())
}

/// The parts Zuppa reads of what yt-dlp says about a song.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Info {
    title: Option<String>,
    track: Option<String>,
    artist: Option<String>,
    artists: Option<Vec<String>>,
    album: Option<String>,
    channel: Option<String>,
    duration: Option<f64>,
}

impl Info {
    fn name(&self) -> String {
        self.track.clone().or_else(|| self.title.clone()).unwrap_or_default()
    }

    /// Without the " - Topic" of channels YouTube makes for artists.
    fn by(&self) -> String {
        let listed = self.artists.as_ref().filter(|a| !a.is_empty()).map(|a| a.join(", "));
        let channel = || self.channel.as_ref().map(|c| c.trim_end_matches(" - Topic").to_owned());
        listed.or_else(|| self.artist.clone()).or_else(channel).unwrap_or_default()
    }
}

/// An album or song on YouTube, before downloading it.
#[derive(Debug)]
pub struct Found {
    pub title: String,
    pub artist: String,
    pub songs: usize,
    pub seconds: f64,
    /// The album's playlist, or the song.
    pub id: String,
}

impl Found {
    fn size(&self) -> i64 {
        (self.seconds * BYTES_PER_SEC) as i64
    }

    pub fn length(&self) -> String {
        let s = self.seconds.round() as i64;
        format!("{}:{:02}", s / 60, s % 60)
    }

    /// Named like other releases, with the format so that quality profiles apply.
    pub fn release_title(&self) -> String {
        format!("{} - {} [AAC] ({} track{})", self.artist, self.title, self.songs, if self.songs == 1 { "" } else { "s" })
    }
}

#[derive(Deserialize)]
struct Playlist<T> {
    id: String,
    title: Option<String>,
    playlist_count: Option<usize>,
    entries: Vec<T>,
}

fn read_album(json: &[u8]) -> anyhow::Result<Found> {
    let p: Playlist<Info> = serde_json::from_slice(json).context("reading what yt-dlp found")?;
    ensure!(album_id(&p.id) && !p.entries.is_empty(), "YouTube has no songs for this album");
    // YouTube leaves out songs it can't play here.
    let total = p.playlist_count.unwrap_or(0).max(p.entries.len());
    ensure!(p.entries.len() == total, "only {} of the album's {total} songs are available", p.entries.len());
    let title = p.title.unwrap_or_default();
    let title = ["Album - ", "EP - ", "Single - "].iter().find_map(|k| title.strip_prefix(k)).unwrap_or(&title).to_owned();
    // The artist most songs are by, as single songs can have guests.
    let by: Vec<String> = p.entries.iter().map(Info::by).collect();
    let artist = by.iter().max_by_key(|a| by.iter().filter(|b| b == a).count()).cloned().unwrap_or_default();
    Ok(Found { title, artist, songs: total, seconds: p.entries.iter().filter_map(|e| e.duration).sum(), id: p.id })
}

/// Looks up what a link points to; downloads nothing.
pub async fn look(target: &Target) -> anyhow::Result<Found> {
    match target {
        Target::Album(id) => {
            let url =
                if id.starts_with("MPREb_") { format!("https://music.youtube.com/browse/{id}") } else { format!("https://www.youtube.com/playlist?list={id}") };
            read_album(&lookup(&["-J", "--flat-playlist", &url]).await?)
        }
        Target::Song(id) => {
            let i: Info = serde_json::from_slice(&lookup(&["-J", "--no-playlist", &song_url(id)]).await?).context("reading what yt-dlp found")?;
            Ok(Found { title: i.name(), artist: i.by(), songs: 1, seconds: i.duration.unwrap_or(0.0), id: id.clone() })
        }
    }
}

fn song_url(id: &str) -> String {
    format!("https://www.youtube.com/watch?v={id}")
}

/// The first albums YouTube Music finds, as releases.
pub async fn search(client_id: i64, query: &str, label: &str) -> anyhow::Result<Vec<Release>> {
    #[derive(Deserialize)]
    struct Hit {
        id: String,
    }
    let mut url = reqwest::Url::parse_with_params("https://music.youtube.com/search", [("q", query)])?;
    url.set_fragment(Some("albums"));
    let json = lookup(&["-J", "--flat-playlist", "--playlist-end", &RESULTS.to_string(), url.as_str()]).await?;
    let hits: Playlist<Hit> = serde_json::from_slice(&json).context("reading what yt-dlp found")?;
    // Together, but read in YouTube's order, which has the best match first.
    let looks: Vec<_> = hits.entries.into_iter().filter(|h| album_id(&h.id)).map(|h| tokio::spawn(async move { look(&Target::Album(h.id)).await })).collect();
    let (mut out, mut error) = (Vec::new(), None);
    for l in looks {
        match l.await? {
            Ok(a) => out.push(Release {
                title: a.release_title(),
                link: album_link(client_id, &a.id),
                size: a.size(),
                files: Some(a.songs as i64),
                seeders: None,
                indexer: Some(label.to_owned()),
            }),
            Err(e) => error = Some(e),
        }
    }
    match error {
        Some(e) if out.is_empty() => Err(e),
        _ => Ok(out),
    }
}

/// A download that is waiting or running.
struct Job {
    task: tokio::task::JoinHandle<()>,
    progress: Progress,
}

#[derive(Clone, Copy, Default)]
struct Progress {
    running: bool,
    /// 0.0 to 1.0
    done: f64,
    size: i64,
    speed: i64,
}

static JOBS: Mutex<Option<HashMap<i64, Job>>> = Mutex::new(None);
/// Held by the download that is running: YouTube blocks those who ask too much at once.
static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn with_jobs<T>(f: impl FnOnce(&mut HashMap<i64, Job>) -> T) -> T {
    f(JOBS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default())
}

fn update(id: i64, f: impl FnOnce(&mut Progress)) {
    with_jobs(|j| {
        if let Some(j) = j.get_mut(&id) {
            f(&mut j.progress)
        }
    })
}

async fn dir(db: &PgPool) -> anyhow::Result<PathBuf> {
    Ok(Path::new(&library::library_path(db).await?).join(library::UPGRADES_DIR).join("ytdlp"))
}

fn part(dir: &Path, id: i64) -> PathBuf {
    dir.join(format!("{id}.part"))
}

async fn delete(dir: &Path) -> anyhow::Result<()> {
    match tokio::fs::remove_dir_all(dir).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).with_context(|| format!("deleting {}", dir.display())),
        _ => Ok(()),
    }
}

/// Queues download `id`, unless it already is.
pub fn start(db: &PgPool, id: i64, pick: Pick) {
    let db = db.clone();
    with_jobs(|jobs| {
        jobs.entry(id).or_insert_with(|| {
            let task = tokio::spawn(async move {
                let _one = ONE.lock().await;
                update(id, |p| p.running = true);
                let failed = download(&db, id, &pick).await.err();
                with_jobs(|j| j.remove(&id));
                let Some(e) = failed else { return };
                if let Ok(dir) = dir(&db).await {
                    let _ = delete(&part(&dir, id)).await;
                }
                if let Err(e) = crate::downloads::download_failed(&db, id, format!("{e:#}")).await {
                    tracing::warn!("saving why download {id} failed: {e:#}");
                }
            });
            Job { task, progress: Progress::default() }
        });
    });
}

/// Starts the downloads a restart cut off, and deletes the folders of those Zuppa no longer knows.
pub async fn resume(db: &PgPool) -> anyhow::Result<()> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as("SELECT id, link, state FROM downloads WHERE link LIKE 'ytdlp:%' ORDER BY id").fetch_all(db).await?;
    let dir = dir(db).await?;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let id = name.trim_end_matches(".part").parse::<i64>().ok();
            if id.is_some_and(|id| !rows.iter().any(|r| r.0 == id)) {
                delete(&e.path()).await?;
            }
        }
    }
    for (id, link, state) in rows {
        if let Some((_, pick)) = parse_link(&link).filter(|_| state == "downloading" && !dir.join(id.to_string()).exists()) {
            start(db, id, pick);
        }
    }
    Ok(())
}

/// Stops download `id` and deletes its files; nothing else has them, unlike a torrent's.
pub async fn remove(db: &PgPool, id: i64) -> anyhow::Result<()> {
    if let Some(job) = with_jobs(|j| j.remove(&id)) {
        job.task.abort();
        // Until it has really stopped, it could still write.
        let _ = job.task.await;
    }
    let dir = dir(db).await?;
    delete(&part(&dir, id)).await?;
    delete(&dir.join(id.to_string())).await
}

/// This client's downloads, as `Torrent`s so the Downloads page and importer treat them like torrents.
pub async fn items(db: &PgPool, client_id: i64) -> anyhow::Result<Vec<Torrent>> {
    let rows: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, title FROM downloads WHERE client_id = $1 AND link LIKE 'ytdlp:%'").bind(client_id).fetch_all(db).await?;
    let dir = dir(db).await?;
    let mut items = Vec::new();
    for (id, name) in rows {
        let folder = dir.join(id.to_string());
        let (state, p) = if let Some(p) = with_jobs(|j| j.get(&id).map(|j| j.progress)) {
            (if p.running { "downloading" } else { "queuedDL" }, p)
        } else if let Ok(files) = std::fs::read_dir(&folder) {
            let size = files.flatten().filter_map(|f| f.metadata().ok()).map(|m| m.len() as i64).sum();
            ("pausedUP", Progress { done: 1.0, size, ..Default::default() })
        } else {
            continue;
        };
        let left = p.size as f64 * (1.0 - p.done);
        items.push(Torrent {
            name,
            progress: p.done,
            size: p.size,
            // qBittorrent state names, so Torrent::status() reads them.
            state: state.into(),
            dlspeed: p.speed,
            eta: if p.speed > 0 { left as i64 / p.speed } else { 8_640_000 },
            tags: String::new(),
            content_path: folder.to_str().context("non-UTF-8 library path")?.to_owned(),
            hash: String::new(),
            infohash_v1: String::new(),
            infohash_v2: String::new(),
            download_id: Some(id),
            client: String::new(),
        });
    }
    Ok(items)
}

type SongTags = Vec<(&'static str, String, String)>;

/// Downloads into the `.part` folder, tags the songs, then gives the folder its final name.
async fn download(db: &PgPool, id: i64, pick: &Pick) -> anyhow::Result<()> {
    let roots = library::mounted_roots(db).await?;
    let dir = dir(db).await?;
    let part = part(&dir, id);
    library::create_folder(&roots, &part)?;
    let (rg, mbid, album): (i64, String, String) =
        sqlx::query_as("SELECT r.id, r.mbid::text, r.title FROM downloads d JOIN release_groups r ON r.id = d.release_group_id WHERE d.id = $1")
            .bind(id)
            .fetch_one(db)
            .await?;
    let target = match pick {
        Pick::Album(id) => Target::Album(id.clone()),
        Pick::Song(id, ..) => Target::Song(id.clone()),
    };
    let found = look(&target).await?;
    update(id, |p| p.size = found.size());
    let url = match &target {
        Target::Album(_) => format!("https://www.youtube.com/playlist?list={}", found.id),
        Target::Song(id) => song_url(id),
    };
    fetch(id, &part, &url, matches!(target, Target::Song(_)), found.songs).await?;

    let tracks = library::cached_tracklist(db, rg, &mbid).await.unwrap_or_default();
    let tag = |k: &'static str, v: String| (k, String::new(), v);
    let mut songs: Vec<(PathBuf, SongTags)> = Vec::new();
    for n in 1..=found.songs {
        let (file, about) = (part.join(format!("{n:03}.m4a")), part.join(format!("{n:03}.info.json")));
        ensure!(file.is_file(), "song {n} of {} is missing", found.songs);
        let info: Info = serde_json::from_slice(&tokio::fs::read(&about).await?).context("reading what yt-dlp says about a song")?;
        let mut tags = vec![tag("Artist", info.by())];
        match pick {
            // The user said which song of which album this is.
            Pick::Song(_, disc, track) => {
                let title = tracks.iter().find(|t| (t.disc, t.position) == (*disc, *track)).map_or_else(|| info.name(), |t| t.title.clone());
                tags.extend([tag("Title", title), tag("Album", album.clone()), tag("Track", track.to_string()), tag("Disc", disc.to_string())]);
            }
            // YouTube's own album name, so that the import notices another edition.
            Pick::Album(_) => {
                let on = info.album.clone().unwrap_or_else(|| found.title.clone());
                tags.extend([tag("Title", info.name()), tag("Album", on)]);
                // YouTube numbers songs through all discs.
                match tracks.get(n - 1).filter(|_| tracks.len() == found.songs) {
                    Some(t) => tags.extend([tag("Track", t.position.to_string()), tag("Disc", t.disc.to_string())]),
                    None => tags.push(tag("Track", n.to_string())),
                }
            }
        }
        tags.retain(|t| !t.2.is_empty());
        songs.push((file, tags));
    }
    let part2 = part.clone();
    tokio::task::spawn_blocking(move || {
        for (file, tags) in songs {
            let from = file.to_str().context("non-UTF-8 library path")?.to_owned();
            library::apply_one(&library::PreviewRow { from, to: None, tags, confidence: 1.0 }, &roots).context("tagging a song")?;
        }
        // Only the songs are left.
        for e in std::fs::read_dir(&part2)?.flatten().filter(|e| e.path().extension().is_none_or(|x| x != "m4a")) {
            std::fs::remove_file(e.path())?;
        }
        anyhow::Ok(())
    })
    .await??;
    // Its album or artist may have been removed meanwhile.
    let wanted: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM downloads WHERE id = $1)").bind(id).fetch_one(db).await?;
    if !wanted {
        return delete(&part).await;
    }
    tokio::fs::rename(&part, dir.join(id.to_string())).await.context("finishing the download")
}

/// Runs yt-dlp for the songs of `url`, saved as `001.m4a` and so on with what it knows of each as `001.info.json`.
async fn fetch(id: i64, part: &Path, url: &str, single: bool, songs: usize) -> anyhow::Result<()> {
    let name = if single { "001.%(ext)s" } else { "%(playlist_index)03d.%(ext)s" };
    let mut args = vec!["--abort-on-error", "--write-info-json", "--no-write-playlist-metafiles", "-f", "ba[ext=m4a]"];
    args.extend(["--quiet", "--progress", "--newline", "--progress-delta", "1"]);
    args.extend(["--progress-template", "download:%(info.playlist_index)s %(progress.downloaded_bytes)s %(progress.total_bytes)s %(progress.speed)s"]);
    args.extend(["-P", part.to_str().context("non-UTF-8 library path")?, "-o", name]);
    args.extend([if single { "--no-playlist" } else { "--yes-playlist" }, url]);
    let mut child = command(&args).spawn().map_err(not_started)?;
    let mut lines = BufReader::new(child.stdout.take().context("no output")?).lines();
    let mut stderr = child.stderr.take().context("no output")?;
    let errors = tokio::spawn(async move {
        let mut text = Vec::new();
        let _ = stderr.read_to_end(&mut text).await;
        String::from_utf8_lossy(&text).into_owned()
    });
    while let Some(line) = tokio::time::timeout(STALLED, lines.next_line()).await.context("the download stalled")?? {
        if let Some((done, speed)) = progress(&line, songs) {
            update(id, |p| (p.done, p.speed) = (done, speed));
        }
    }
    let status = tokio::time::timeout(STALLED, child.wait()).await.context("the download stalled")??;
    ensure!(status.success(), "yt-dlp: {}", reason(&errors.await?));
    Ok(())
}

/// (share of the whole download done, bytes per second) from "<song number> <bytes> <total> <speed>"; unknown ones are "NA".
fn progress(line: &str, songs: usize) -> Option<(f64, i64)> {
    let mut words = line.split_whitespace();
    let song = words.next()?.parse().unwrap_or(1.0);
    let mut number = || words.next()?.parse::<f64>().ok();
    let (bytes, total, speed) = (number()?, number(), number());
    let part = total.filter(|t| *t > 0.0).map_or(0.0, |t| bytes / t);
    Some((((song - 1.0 + part) / songs as f64).clamp(0.0, 1.0), speed.unwrap_or(0.0) as i64))
}

/// Refuses a link that isn't one of this client's, and says at once when yt-dlp can't run.
pub async fn add(db: &PgPool, id: i64, link: &str) -> anyhow::Result<()> {
    let Some((_, pick)) = parse_link(link) else { bail!("not a YouTube result") };
    version().await?;
    start(db, id, pick);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALBUM: &str = "OLAK5uy_testalbum";
    const SONG: &str = "abcdefghij1";

    /// A stand-in for yt-dlp: an album of two songs (search, lookup and download), one song, and an album that breaks off.
    pub(super) fn fake_program() -> &'static Path {
        static FILE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        FILE.get_or_init(|| {
            let dir = std::env::temp_dir().join(format!("zuppa-ytdlp-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("song.m4a"), include_bytes!("silence.m4a")).unwrap();
            let file = dir.join("yt-dlp");
            let script = r#"#!/bin/sh
here=$(dirname "$0"); args="$*"
while [ $# -gt 0 ]; do [ "$1" = -P ] && out=$2; url=$1; shift; done
song() { cp "$here/song.m4a" "$out/$1.m4a"; echo "{\"title\":\"$2\",\"artists\":[\"A\"],\"album\":$3}" > "$out/$1.info.json"; }
case "$args" in
  *--version*) echo 2026.01.01;;
  *-J*search*) echo '{"id":"x","entries":[{"id":"MPREb_1"},{"id":"channel!"}]}';;
  *-J*watch*) echo '{"title":"A - Two (Video)","channel":"A - Topic","duration":60}';;
  *-J*) echo '{"id":"'${url##*=}'","title":"Album - B","playlist_count":2,"entries":[{"title":"One","channel":"A","duration":60},{"title":"Two","channel":"A","duration":61}]}' | sed 's|https.*MPREb_1|OLAK5uy_testalbum|';;
  *slow*) sleep 60;;
  *broken*) song 001 One '"B"'; echo 'ERROR: [youtube] abc: This video is unavailable' >&2; exit 1;;
  *watch*) echo "NA 5 10 7"; song 001 Two null;;
  *) echo "1 5 10 7"; song 001 One '"B"'; song 002 Two '"B"';;
esac
"#;
            std::fs::write(&file, script).unwrap();
            std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            file
        })
    }

    #[test]
    fn reads_pasted_links() {
        let song = Ok(Target::Song(SONG.into()));
        for u in [
            "https://www.youtube.com/watch?v=abcdefghij1",
            " music.youtube.com/watch?v=abcdefghij1&list=OLAK5uy_x ",
            "https://youtu.be/abcdefghij1?si=x",
            "https://youtube.com/shorts/abcdefghij1",
        ] {
            assert_eq!(read_url(u), song, "{u}");
        }
        assert_eq!(read_url("https://music.youtube.com/playlist?list=OLAK5uy_x-1"), Ok(Target::Album("OLAK5uy_x-1".into())));
        assert_eq!(read_url("https://music.youtube.com/browse/MPREb_x"), Ok(Target::Album("MPREb_x".into())));
        for u in [
            "",
            "https://example.com/watch?v=abcdefghij1",
            "https://youtube.com.example.com/watch?v=abcdefghij1",
            "file:///etc/passwd",
            "https://youtube.com/watch?v=short",
            "https://youtube.com/watch?v=abcdefghij%22",
            "https://youtube.com/playlist?list=PLmine",
            "https://youtube.com/playlist?list=OLAK5uy_%26x",
            "https://youtube.com/@someone",
        ] {
            assert!(read_url(u).is_err(), "{u}");
        }
    }

    #[test]
    fn links_round_trip() {
        assert_eq!(parse_link(&album_link(3, ALBUM)), Some((3, Pick::Album(ALBUM.into()))));
        let song = song_link(3, SONG, 2, 5);
        assert_eq!((parse_link(&song), single_song(&song)), (Some((3, Pick::Song(SONG.into(), 2, 5))), Some((2, 5))));
        for l in ["ytdlp:3:album:--exec", "ytdlp:3:song:abcdefghij1", "ytdlp:x:album:OLAK5uy_x", "ytdlp:", "slskd:1:1:ab"] {
            assert_eq!(parse_link(l), None, "{l}");
        }
    }

    #[test]
    fn progress_counts_songs() {
        assert_eq!(progress("3 5 10 100.5", 4), Some((0.625, 100)));
        assert_eq!(progress("NA 5 10 NA", 1), Some((0.5, 0)));
        assert_eq!(progress("1 5 NA NA", 2), Some((0.0, 0)));
        assert_eq!(progress("something else", 2), None);
    }

    #[test]
    fn reasons_are_short() {
        assert_eq!(reason("WARNING: x\nERROR: [youtube] abc: This video is unavailable\n"), "abc: This video is unavailable");
        assert_eq!(reason(""), "it gave no reason");
    }

    #[test]
    fn incomplete_albums_are_refused() {
        let json = br#"{"id":"OLAK5uy_x","title":"Album - B","playlist_count":3,"entries":[{"title":"One"}]}"#;
        assert!(read_album(json).unwrap_err().to_string().contains("only 1 of the album's 3"));
    }

    #[tokio::test]
    async fn search_lists_albums() {
        let found = search(7, "A B", "YT").await.unwrap();
        assert_eq!(found.len(), 1);
        let r = &found[0];
        assert_eq!((r.title.as_str(), r.link.as_str(), r.files), ("A - B [AAC] (2 tracks)", "ytdlp:7:album:OLAK5uy_testalbum", Some(2)));
    }

    /// Waits until download `id` is no longer queued or running.
    async fn settled(id: i64) {
        for _ in 0..200 {
            if with_jobs(|j| !j.contains_key(&id)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("download {id} never ended");
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn downloads_albums_and_songs(db: PgPool) {
        // Other databases use the same download ids, and jobs are kept by id.
        sqlx::query("SELECT setval('downloads_id_seq', 910000)").execute(&db).await.unwrap();
        let lib = std::env::temp_dir().join(format!("zuppa-ytdlp-lib-{}", std::process::id()));
        std::fs::create_dir_all(&lib).unwrap();
        library::set_library_path(&db, lib.to_str().unwrap()).await.unwrap();
        let rg: i64 = sqlx::query_scalar(
            "WITH a AS (INSERT INTO artists (mbid, name, sort_name) VALUES (gen_random_uuid(), 'A', 'A') RETURNING id)
             INSERT INTO release_groups (artist_id, mbid, title, first_release_date, tracks_fetched) SELECT id, gen_random_uuid(), 'B', '2000', true FROM a RETURNING id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO tracks (release_group_id, disc, position, title, recording_id) VALUES ($1, 1, 1, 'One', ''), ($1, 2, 1, 'Two', '')")
            .bind(rg)
            .execute(&db)
            .await
            .unwrap();
        let client: i64 =
            sqlx::query_scalar("INSERT INTO download_clients (kind, name, url) VALUES ('ytdlp', 'YT', '') RETURNING id").fetch_one(&db).await.unwrap();
        let send = async |link: String| {
            library::send(&db, rg, "T", &link).await.unwrap();
            let id: i64 = sqlx::query_scalar("SELECT max(id) FROM downloads").fetch_one(&db).await.unwrap();
            settled(id).await;
            id
        };
        let state =
            async |id: i64| sqlx::query_as::<_, (String, String)>("SELECT state, message FROM downloads WHERE id = $1").bind(id).fetch_one(&db).await.unwrap();
        let import = async |id: i64| {
            let t = items(&db, client).await.unwrap().into_iter().find(|t| t.download_id == Some(id)).expect("listed");
            assert!(t.done());
            crate::downloads::finish(&db, id, &t.content_path, false, &[]).await.unwrap();
        };
        let work = lib.join(library::UPGRADES_DIR).join("ytdlp");
        let count = async || sqlx::query_scalar::<_, i64>("SELECT count(*) FROM files").fetch_one(&db).await.unwrap();

        // One song goes into an album without files, tagged as the song the user picked.
        let song = send(song_link(client, SONG, 2, 1)).await;
        let t = library::read_tags(&work.join(song.to_string()).join("001.m4a"));
        assert_eq!((t.title.as_deref(), t.album.as_deref(), t.disc, t.track), (Some("Two"), Some("B"), Some(2), Some(1)));
        import(song).await;
        assert_eq!((state(song).await.0.as_str(), count().await), ("imported", 1));
        assert!(!work.join(song.to_string()).exists(), "cleaned up");
        // As the scan does.
        sqlx::query("UPDATE files SET disc = 2, track = 1").execute(&db).await.unwrap();

        // Another joins it instead of replacing it; the same one again waits for the user.
        let other = send(song_link(client, SONG, 1, 1)).await;
        import(other).await;
        assert_eq!((state(other).await.0.as_str(), count().await), ("imported", 2));
        let again = send(song_link(client, SONG, 2, 1)).await;
        import(again).await;
        let (s, why) = state(again).await;
        assert_eq!((s.as_str(), count().await), ("review", 2));
        assert!(why.contains("already has this song"), "{why}");

        // A whole album is an upgrade now, with disc numbers from the tracklist.
        let album = send(album_link(client, ALBUM)).await;
        let t = library::read_tags(&work.join(album.to_string()).join("002.m4a"));
        assert_eq!((t.title.as_deref(), t.disc, t.track), (Some("Two"), Some(2), Some(1)));
        import(album).await;
        assert_eq!((state(album).await.0.as_str(), count().await), ("upgrade", 2));

        // One that breaks off says why and leaves nothing.
        let broken = send(album_link(client, "OLAK5uy_broken")).await;
        assert_eq!(state(broken).await, ("failed".to_owned(), "yt-dlp: abc: This video is unavailable".to_owned()));
        assert!(!part(&work, broken).exists());

        // Removing a running one stops it.
        library::send(&db, rg, "T", &album_link(client, "OLAK5uy_slow")).await.unwrap();
        let slow: i64 = sqlx::query_scalar("SELECT max(id) FROM downloads").fetch_one(&db).await.unwrap();
        while !part(&work, slow).exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        crate::downloads::forget(&db, slow, "downloading", false, false, false).await.unwrap();
        assert!(with_jobs(|j| !j.contains_key(&slow)) && !part(&work, slow).exists());

        // After a restart: a cut-off download goes on, and a folder without a row goes away.
        let cut: i64 = sqlx::query_scalar("INSERT INTO downloads (release_group_id, title, client_id, link) VALUES ($1, 'T', $2, $3) RETURNING id")
            .bind(rg)
            .bind(client)
            .bind(album_link(client, ALBUM))
            .fetch_one(&db)
            .await
            .unwrap();
        std::fs::create_dir_all(work.join("5")).unwrap();
        resume(&db).await.unwrap();
        settled(cut).await;
        assert!(work.join(cut.to_string()).join("002.m4a").exists() && !work.join("5").exists());
        std::fs::remove_dir_all(&lib).unwrap();
    }
}
