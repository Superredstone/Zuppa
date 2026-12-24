//! The Retag page: suggests correct tags for library files and writes them for each song the user accepts.
use anyhow::Context;
use askama::Template;
use axum::{
    Form, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use serde::Deserialize;
use sqlx::PgPool;

use crate::{
    AppError, AppState,
    auth::User,
    custom,
    downloads::leading_number,
    library::{self, Tags},
    metadata::{self, musicbrainz::Track},
    render,
    sources::torznab::words,
};

pub fn routes() -> Router<AppState> {
    Router::new().route("/library/retag", get(page)).route("/library/retag/next", get(next)).route("/library/retag/files/{id}", get(song).post(accept))
}

/// The track a file is, as an index into `tracks`, and whether that is a guess from its name.
fn pair(t: &Tags, stem: &str, tracks: &[Track]) -> Option<(usize, bool)> {
    // The only track with this number on the file's disc, or on any disc without a disc tag.
    let by_number = |among: &[usize], n: Option<i32>| {
        let mut hits = among.iter().filter(|&&i| Some(tracks[i].position) == n && t.disc.is_none_or(|d| d == tracks[i].disc));
        hits.next().copied().filter(|_| hits.next().is_none())
    };
    let all: Vec<usize> = (0..tracks.len()).collect();
    let same_id: Vec<usize> = all.iter().copied().filter(|&i| t.mb_recording_id.as_ref() == Some(&tracks[i].recording_id)).collect();
    if let Some(i) = if same_id.len() == 1 { Some(same_id[0]) } else { by_number(&same_id, t.track) } {
        return Some((i, false));
    }
    let titles: Vec<String> = tracks.iter().map(|x| words(&x.title)).collect();

    let mut equal_titles = false;
    if let Some(title) = t.title.as_deref().map(words) {
        let same: Vec<usize> = all.iter().copied().filter(|&i| !title.trim().is_empty() && titles[i] == title).collect();
        if let Some(i) = if same.len() == 1 { Some(same[0]) } else { by_number(&same, t.track) } {
            return Some((i, false));
        }
        equal_titles = same.len() > 1;
    }
    // On another edition the same number can be another song.
    let fits = |&i: &usize| t.title.as_deref().is_none_or(|title| alike(title, &tracks[i].title));
    // Between equal titles, a number alone must not pick a differently titled track.
    if let Some(i) = by_number(&all, t.track).filter(|_| !equal_titles).filter(fits) {
        return Some((i, false));
    }

    // Without the " (2)" of a second copy.
    let bare = stem.rsplit_once(" (").filter(|(_, n)| n.strip_suffix(')').is_some_and(|n| n.parse::<u32>().is_ok())).map_or(stem, |(bare, _)| bare);
    let name = words(bare);
    let ends: Vec<usize> = all.iter().copied().filter(|&i| !titles[i].trim().is_empty() && name.ends_with(&titles[i])).collect();
    let longest = ends.iter().map(|&i| titles[i].len()).max();
    let best: Vec<usize> = ends.into_iter().filter(|&i| Some(titles[i].len()) == longest).collect();
    let found = match best[..] {
        [i] => Some(i),
        [] => by_number(&all, number_in_name(bare)),
        _ => by_number(&best, number_in_name(bare)),
    };
    found.filter(fits).map(|i| (i, true))
}

/// Whether a file's title can be this track's: no real title ("Track 03"), one inside the other, or half the letter
/// pairs in common ("Untraveled" / "Untravelled"). What is in brackets, such as "(Live)" or "(X remix)", doesn't count.
fn alike(title: &str, track: &str) -> bool {
    let main = |s: &str| {
        let mut depth = 0;
        let outside = s.chars().filter(|c| {
            depth += i32::from(matches!(c, '(' | '['));
            let keep = depth <= 0;
            depth -= i32::from(matches!(c, ')' | ']'));
            keep
        });
        let main = words(&outside.collect::<String>());
        if main.contains(char::is_alphanumeric) { main } else { words(s) }
    };
    let (a, b) = (main(title), main(track));
    let no_title = !a.contains(char::is_alphanumeric) || a.trim().strip_prefix("track ").is_some_and(|n| n.parse::<u32>().is_ok());
    if no_title || a.contains(&b) || b.contains(&a) {
        return true;
    }
    let pairs = |s: &str| s.chars().zip(s.chars().skip(1)).collect::<Vec<_>>();
    let (a, mut b) = (pairs(a.trim()), pairs(b.trim()));
    let total = a.len() + b.len();
    let shared = a.iter().filter(|&x| b.iter().position(|y| y == x).map(|i| b.swap_remove(i)).is_some()).count();
    shared * 4 >= total.max(1)
}

/// "Artist - Album - 00 - Artist - Album - 03 - Numb" → 3
fn number_in_name(stem: &str) -> Option<i32> {
    // "1-03" is disc 1, track 3.
    let without_disc = |s| match str::split_once(s, '-') {
        Some((d, n)) if matches!(d.len(), 1 | 2) && d.bytes().all(|b| b.is_ascii_digit()) && n.starts_with(|c: char| c.is_ascii_digit()) => n,
        _ => s,
    };
    stem.rsplit(" - ")
        .map(without_disc)
        .filter(|p| p.len() <= 3 && p.bytes().all(|b| b.is_ascii_digit()))
        .filter_map(|p| p.parse().ok().filter(|&n| n > 0))
        .next()
        .or_else(|| leading_number(without_disc(stem)))
}

/// Seconds the file's length is off the track's, when over 10. None when either is unknown or 0.
fn length_off(track: &Track, duration: Option<i32>) -> Option<i32> {
    let expected = (track.length_ms.filter(|&ms| ms > 0)? + 500) / 1000;
    let off = (duration.filter(|&d| d > 0)? - expected).abs();
    (off > 10).then_some(off)
}

#[derive(sqlx::FromRow)]
struct Album {
    id: i64,
    mbid: String,
    title: String,
    artist: String,
    year: String,
    custom: bool,
}

/// One line of a song's form. `new` is the suggestion, or `now` when there is none.
struct Field {
    label: &'static str,
    name: &'static str,
    now: String,
    /// The tag's whole text, which `now` may be only a part of.
    full: String,
    new: String,
    editable: bool,
}

impl Field {
    fn changed(&self) -> bool {
        self.now != self.new
    }

    /// Worth listing in the whole library. Not: a missing ID, a title that differs only in case or punctuation,
    /// another year (often the reissue's) or a missing disc number on a single disc.
    fn matters(&self, several_discs: bool) -> bool {
        let letters = |s: &str| words(s).replace(' ', "");
        let trivial = match self.name {
            "" => self.now.is_empty(),
            "title" => !self.now.is_empty() && letters(&self.now) == letters(&self.new),
            "year" => !self.now.is_empty(),
            "disc" => self.now.is_empty() && !several_discs,
            _ => false,
        };
        self.changed() && !trivial
    }

    /// What the form shows as the current value: all that a change or a hand edit replaces.
    fn shown(&self) -> &str {
        // "07" says no more than 7, so it isn't worth a line under an unchanged field.
        let same_number = self.full.parse::<i32>().is_ok_and(|n| self.now.parse() == Ok(n));
        if same_number && !self.changed() { &self.now } else { &self.full }
    }

    /// What the form's input holds: nothing for a value `check` refuses (track 0), which leaves that tag as it is.
    fn input(&self) -> &str {
        if check_one(self.name, &self.new).is_ok() { &self.new } else { "" }
    }
}

/// Typographic quotes, dashes and ellipsis as ASCII.
fn plain(s: &str) -> String {
    s.replace(['’', '‘'], "'").replace(['“', '”'], "\"").replace(['‐', '‑', '–', '—'], "-").replace('…', "...")
}

/// The file's value of the tag `suggest` lists as `label`.
fn value(t: &Tags, label: &str) -> String {
    let number = |n: Option<i32>| n.map(|n| n.to_string());
    match label {
        "Title" => t.title.clone(),
        "Artist" => t.artist.clone(),
        "Album artist" => t.album_artist.clone(),
        "Album" => t.album.clone(),
        "Track" => number(t.track),
        "Disc" => number(t.disc),
        "Year" => t.year.clone(),
        "Recording ID" => t.mb_recording_id.clone(),
        "Release group ID" => t.mb_release_group_id.clone(),
        _ => None,
    }
    .unwrap_or_default()
}

/// All nine tags in the order Title, Artist, Album artist, Album, Track, Disc, Year, Recording ID, Release group ID.
/// `typed` = the track was typed by hand, so its recording ID isn't MusicBrainz's.
fn suggest(t: &Tags, stem: &str, album: &Album, track: Option<&Track>, typed: bool) -> Vec<Field> {
    // Without a `name` the field is only shown.
    let field = |label, name: &'static str, new: Option<String>| {
        let now = value(t, label);
        let full = t.full.iter().find(|(l, _)| *l == label).map_or_else(|| now.clone(), |(_, text)| text.clone());
        // A pregap track's number 0 can't be written.
        let new = new.filter(|n| !n.is_empty() && check_one(name, n).is_ok()).unwrap_or_else(|| now.clone());
        Field { label, name, now, full, new, editable: !name.is_empty() }
    };
    let title = track.map(|x| x.title.clone()).filter(|new| t.title.as_deref().is_none_or(|now| plain(now) != plain(new)));
    let artist = (t.artist.is_none() && album.artist != "Various Artists").then(|| album.artist.clone());
    let number = track.map(|x| x.position).or_else(|| number_in_name(stem).filter(|_| t.track.is_none()));
    let recording = track.filter(|_| !album.custom && !typed).map(|x| x.recording_id.clone());
    let group = (!album.custom).then(|| album.mbid.clone());
    vec![
        field("Title", "title", title),
        field("Artist", "artist", artist),
        field("Album artist", "album_artist", Some(album.artist.clone())),
        field("Album", "album", Some(album.title.clone())),
        field("Track", "track", number.map(|n| n.to_string())),
        field("Disc", "disc", track.map(|x| x.disc.to_string())),
        field("Year", "year", Some(album.year.clone())),
        field("Recording ID", "", recording),
        field("Release group ID", "", group),
    ]
}

/// A library file whose album is certain enough to retag it.
#[derive(sqlx::FromRow)]
struct File {
    id: i64,
    path: String,
    duration: Option<i32>,
    album_id: i64,
}

/// This file, or this album's files. Those in the review queue are left out.
async fn files(db: &PgPool, id: Option<i64>, album: Option<i64>) -> Result<Vec<File>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, path, duration, release_group_id AS album_id FROM files
         WHERE (id = $1 OR release_group_id = $2) AND release_group_id IS NOT NULL AND match_confidence >= $3
         ORDER BY disc, track, path",
    )
    .bind(id)
    .bind(album)
    .bind(library::review_below(db).await?)
    .fetch_all(db)
    .await
}

/// An album and the songs its files can be.
struct Tracklist {
    album: Album,
    tracks: Vec<Track>,
    /// (disc, position) of the songs typed by hand.
    typed: Vec<(i32, i32)>,
    /// The source couldn't be reached, so `tracks` is empty.
    failed: bool,
}

impl Tracklist {
    async fn load(db: &PgPool, album: i64) -> anyhow::Result<Self> {
        let album: Album = sqlx::query_as(
            "SELECT r.id, r.mbid::text AS mbid, r.title, a.name AS artist, left(r.first_release_date, 4) AS year, r.custom
             FROM release_groups r JOIN artists a ON a.id = r.artist_id WHERE r.id = $1",
        )
        .bind(album)
        .fetch_one(db)
        .await?;
        let (tracks, failed) = match library::cached_tracklist(db, album.id, &album.mbid).await {
            Ok(t) => (t, false),
            Err(e) => {
                tracing::warn!("tracklist for {}: {e:#}", album.mbid);
                (Vec::new(), true)
            }
        };
        let typed = custom::songs(db, album.id).await?.iter().map(|s| (s.disc, s.position)).collect();
        Ok(Self { album, tracks, typed, failed })
    }

    /// Reads the file and suggests its tags. `song` is the picked track ("" = none); None finds it.
    fn row(&self, file: &File, song: Option<&str>) -> SongRow {
        let path = std::path::Path::new(&file.path);
        let mut row = SongRow {
            id: file.id,
            path: file.path.clone(),
            album_id: self.album.id,
            songs: self.tracks.iter().map(|t| (key(t), format!("{}-{:02} {}", t.disc, t.position, t.title))).collect(),
            song: String::new(),
            guessed: false,
            length_off: None,
            fields: Vec::new(),
            seen: String::new(),
            error: String::new(),
            saved: false,
        };
        // The stamp first: a change while the tags are read then makes it out of date.
        let (seen, tags) = match stamp(path).map_err(anyhow::Error::from).and_then(|s| Ok((s, library::try_read_tags(path)?))) {
            Ok(read) => read,
            Err(e) => {
                row.error = format!("{e:#}");
                return row;
            }
        };
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        let found = match song {
            Some(song) => self.tracks.iter().position(|t| key(t) == song).map(|i| (i, false)),
            None => pair(&tags, stem, &self.tracks),
        };
        let track = found.map(|(i, _)| &self.tracks[i]);
        row.seen = seen;
        row.song = track.map(key).unwrap_or_default();
        row.guessed = found.is_some_and(|(_, guessed)| guessed);
        row.length_off = track.and_then(|t| length_off(t, file.duration));
        row.fields = suggest(&tags, stem, &self.album, track, track.is_some_and(|t| self.typed.contains(&(t.disc, t.position))));
        row
    }

    /// Writes the accepted values. The tags are None when nothing was saved; the row then says why.
    fn accept(&self, file: &File, f: &Accept) -> (SongRow, Option<Tags>) {
        // Two custom albums have no IDs to tell them apart.
        let same_album = f.album_id == self.album.id;
        let mut row = self.row(file, same_album.then_some(f.song.as_str()));
        if row.fields.is_empty() {
            return (row, None);
        }
        let as_shown = same_album && row.ids() == f.ids;
        let result = (|| {
            anyhow::ensure!(as_shown, "This song's album changed since you opened the page; check the new values");
            check(f).map_err(anyhow::Error::msg)?;
            fill(&mut row.fields, f);
            write(&file.path, &f.seen, &row.fields)
        })();
        match result {
            Ok(tags) => {
                row.saved = true;
                (row, Some(tags))
            }
            Err(e) => {
                tracing::warn!("retagging {}: {e:#}", file.path);
                // On a changed tracklist, the posted song number may be another song.
                let mut row = self.row(file, as_shown.then_some(f.song.as_str()));
                if !row.fields.is_empty() {
                    row.error = format!("{e:#}");
                }
                (row, None)
            }
        }
    }
}

/// A track in the song select and in `?song=`.
fn key(t: &Track) -> String {
    format!("{}-{}", t.disc, t.position)
}

const CHANGED: &str = "This file changed since you opened the page; check the new values";

/// Size and modification time (ns) as "size-mtime", to notice a file that changed after the preview.
fn stamp(path: &std::path::Path) -> std::io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path)?;
    Ok(format!("{}-{}{:09}", m.len(), m.mtime(), m.mtime_nsec()))
}

#[derive(Deserialize)]
struct Accept {
    /// What the row was made from: the file's stamp, its album, the IDs it showed (only compared) and the track.
    seen: String,
    album_id: i64,
    ids: String,
    song: String,
    title: String,
    artist: String,
    album_artist: String,
    album: String,
    track: String,
    disc: String,
    year: String,
}

/// Trimmed values checked, else a message for the row.
fn check(f: &Accept) -> Result<(), &'static str> {
    [("track", &f.track), ("disc", &f.disc), ("year", &f.year)].into_iter().try_for_each(|(name, v)| check_one(name, v.trim()))
}

fn check_one(name: &str, v: &str) -> Result<(), &'static str> {
    match name {
        _ if v.is_empty() => Ok(()),
        "track" | "disc" if !v.parse().is_ok_and(|n: u32| (1..=999).contains(&n)) => Err("Track and disc must be numbers from 1 to 999"),
        "year" if v.len() != 4 || !v.bytes().all(|b| b.is_ascii_digit()) => Err("The year must have four digits"),
        _ => Ok(()),
    }
}

/// Puts the form's values in the editable fields; an emptied one keeps the tag.
fn fill(fields: &mut [Field], f: &Accept) {
    for field in fields.iter_mut().filter(|x| x.editable) {
        let typed = match field.name {
            "title" => &f.title,
            "artist" => &f.artist,
            "album_artist" => &f.album_artist,
            "album" => &f.album,
            "track" => &f.track,
            "disc" => &f.disc,
            _ => &f.year,
        }
        .trim();
        let typed = match field.name {
            "track" | "disc" => typed.trim_start_matches(['+', '0']),
            _ => typed,
        };
        // Browsers drop line breaks from a text input, which is no edit.
        let kept = typed.is_empty() || typed == field.now.replace(['\r', '\n'], "");
        field.new = if kept { field.now.clone() } else { typed.to_owned() };
    }
}

/// Refuses when `seen` is out of date, writes the changed fields, then reads them back.
fn write(path: &str, seen: &str, fields: &[Field]) -> anyhow::Result<Tags> {
    // One at a time, so the second of two clicks sees what the first one wrote.
    static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let file = std::path::Path::new(path);
    anyhow::ensure!(stamp(file).context("reading file")? == seen, CHANGED);
    let changed: Vec<&Field> = fields.iter().filter(|f| f.changed()).collect();
    let tags = changed.iter().map(|f| (f.label, f.now.clone(), f.new.clone())).collect();
    library::apply_one(&library::PreviewRow { from: path.into(), to: None, tags, confidence: 1.0 }, &[])?;
    let now = library::try_read_tags(file).context("reading the saved tags")?;
    let lost: Vec<&str> = changed.iter().filter(|f| value(&now, f.label) != f.new).map(|f| f.label).collect();
    anyhow::ensure!(lost.is_empty(), "This file's format can't store: {}", lost.join(", "));
    Ok(now)
}

/// One song: its form, that it was saved, or (without fields) why it can't be read.
#[derive(Template)]
#[template(path = "retag_song.html")]
struct SongRow {
    id: i64,
    path: String,
    album_id: i64,
    /// (key, label) of the album's tracks.
    songs: Vec<(String, String)>,
    /// Key of the track the values are from, or "".
    song: String,
    guessed: bool,
    length_off: Option<i32>,
    fields: Vec<Field>,
    seen: String,
    error: String,
    saved: bool,
}

impl SongRow {
    fn file_name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or_default()
    }

    fn changed(&self) -> bool {
        self.fields.iter().any(Field::changed)
    }

    fn matters(&self) -> bool {
        let several_discs = self.songs.iter().any(|(key, _)| !key.starts_with("1-"));
        self.fields.iter().any(|f| f.matters(several_discs))
    }

    /// The IDs the row shows, "" for each one that isn't shown.
    fn ids(&self) -> String {
        let ids = self.fields.iter().filter(|f| !f.editable);
        ids.map(|f| if f.changed() { f.new.as_str() } else { "" }).collect::<Vec<_>>().join(" ")
    }
}

struct Card {
    album: Album,
    rows: Vec<SongRow>,
    /// Songs that need changes, of all `files`.
    changed: usize,
    files: usize,
    /// Where the tracklist couldn't be loaded from.
    failed: Option<&'static str>,
}

/// The files' album with those `listed`. None without files.
async fn card(db: &PgPool, files: Vec<File>, listed: fn(&SongRow) -> bool) -> anyhow::Result<Option<Card>> {
    let Some(first) = files.first() else { return Ok(None) };
    let list = Tracklist::load(db, first.album_id).await?;
    let failed = if list.failed { Some(metadata::source_name(db).await?) } else { None };
    let card = tokio::task::spawn_blocking(move || {
        let mut rows: Vec<SongRow> = files.iter().map(|f| list.row(f, None)).collect();
        rows.retain(|r| listed(r) || !r.error.is_empty());
        let changed = rows.iter().filter(|r| r.changed()).count();
        Card { album: list.album, rows, changed, files: files.len(), failed }
    });
    Ok(Some(card.await?))
}

/// An album's card, or one that says it failed, then the loader of the n-th album. With none, the library's end.
#[derive(Template)]
#[template(path = "retag_album.html")]
struct Albums {
    card: Option<Card>,
    /// (id, artist, title) of an album that couldn't be checked.
    failed: Option<(i64, String, String)>,
    next: Option<u32>,
}

#[derive(Template)]
#[template(path = "retag.html")]
struct RetagPage {
    user: Option<User>,
    albums: Albums,
}

#[derive(Deserialize)]
struct PageQuery {
    album: Option<i64>,
    file: Option<i64>,
}

async fn page(user: User, State(s): State<AppState>, Query(q): Query<PageQuery>) -> Result<Response, AppError> {
    let albums = if q.album.is_none() && q.file.is_none() {
        Albums { card: None, failed: None, next: Some(0) }
    } else {
        let files = files(&s.db, q.file, q.album.filter(|_| q.file.is_none())).await?;
        let Some(card) = card(&s.db, files, if q.file.is_some() { |_| true } else { SongRow::changed }).await? else {
            return Ok(Redirect::to("/library/review").into_response());
        };
        Albums { card: Some(card), failed: None, next: None }
    };
    render(RetagPage { user: Some(user), albums })
}

#[derive(Deserialize)]
struct NextQuery {
    n: u32,
}

/// htmx fragment: the n-th album, unless no song of it matters, and the loader of the one after it.
async fn next(_: User, State(s): State<AppState>, Query(q): Query<NextQuery>) -> Result<Response, AppError> {
    let album: Option<i64> = sqlx::query_scalar(
        "SELECT r.id FROM release_groups r JOIN artists a ON a.id = r.artist_id
         WHERE EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id AND f.match_confidence >= $1)
         ORDER BY a.sort_name, r.first_release_date, r.id LIMIT 1 OFFSET $2",
    )
    .bind(library::review_below(&s.db).await?)
    .bind(i64::from(q.n))
    .fetch_optional(&s.db)
    .await?;
    let Some(id) = album else { return render(Albums { card: None, failed: None, next: None }) };
    let next = Some(q.n + 1);
    let card = async { card(&s.db, files(&s.db, None, album).await?, SongRow::matters).await }.await;
    render(match card {
        Ok(card) => Albums { card: card.filter(|c| !c.rows.is_empty() || c.failed.is_some()), failed: None, next },
        // One bad album must not keep the later ones out of reach.
        Err(e) => {
            tracing::error!("checking the tags of album {id}: {e:#}");
            let (artist, title) = library::album_names(&s.db, id).await?;
            Albums { card: None, failed: Some((id, artist, title)), next }
        }
    })
}

fn gone() -> Response {
    (StatusCode::NOT_FOUND, "This song is no longer in a confirmed album. Reload the page.").into_response()
}

#[derive(Deserialize)]
struct SongQuery {
    #[serde(default)]
    song: String,
}

/// htmx fragment: the song's row with the values of another track.
async fn song(_: User, State(s): State<AppState>, Path(id): Path<i64>, Query(q): Query<SongQuery>) -> Result<Response, AppError> {
    let Some(file) = files(&s.db, Some(id), None).await?.pop() else { return Ok(gone()) };
    let list = Tracklist::load(&s.db, file.album_id).await?;
    render(tokio::task::spawn_blocking(move || list.row(&file, Some(&q.song))).await?)
}

/// Writes one song's tags; its row comes back saved or with an error.
async fn accept(_: User, State(s): State<AppState>, Path(id): Path<i64>, Form(f): Form<Accept>) -> Result<Response, AppError> {
    let Some(file) = files(&s.db, Some(id), None).await?.pop() else { return Ok(gone()) };
    // Spawned so that leaving the page can't stop it between the file and the database.
    render(tokio::spawn(async move { save(&s.db, file, f).await }).await??)
}

async fn save(db: &PgPool, file: File, f: Accept) -> anyhow::Result<SongRow> {
    let list = Tracklist::load(db, file.album_id).await?;
    let (row, tags) = tokio::task::spawn_blocking(move || list.accept(&file, &f)).await?;
    if let Some(t) = tags {
        // Pinned to its album, so an edited album name can't unmatch it at the next scan.
        sqlx::query(
            "UPDATE files SET title = $2, artist = $3, album_artist = $4, album = $5, track = $6, disc = $7, year = $8,
                    mb_recording_id = $9, mb_release_group_id = $10,
                    release_group_id = $11, manual_release_group_id = $11, match_confidence = 1.0
             WHERE id = $1",
        )
        .bind(row.id)
        .bind(t.title)
        .bind(t.artist)
        .bind(t.album_artist)
        .bind(t.album)
        .bind(t.track)
        .bind(t.disc)
        .bind(t.year)
        .bind(t.mb_recording_id)
        .bind(t.mb_release_group_id)
        .bind(row.album_id)
        .execute(db)
        .await?;
        crate::notify::library_changed(db);
    }
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::tests::write_wav;

    fn track(disc: i32, position: i32, title: &str) -> Track {
        Track { disc, position, title: title.into(), recording_id: format!("{disc}-{position}"), length_ms: Some(231_000), format: None }
    }

    fn tags(title: &str, track: Option<i32>) -> Tags {
        Tags { title: Some(title.into()).filter(|t: &String| !t.is_empty()), track, ..Tags::default() }
    }

    #[test]
    fn pairs_by_id_title_number_then_name() {
        let tracks = [track(1, 1, "One More Time"), track(1, 2, "Aerodynamic"), track(1, 3, "Digital Love")];
        let p = |t: &Tags, stem: &str| pair(t, stem, &tracks);
        let by_id = Tags { mb_recording_id: Some("1-1".into()), ..tags("Aerodynamic", None) };
        assert_eq!(p(&by_id, "zzz"), Some((0, false)));
        assert_eq!(p(&tags("digital love!", Some(2)), "zzz"), Some((2, false)));
        assert_eq!(p(&tags("aerodinamic", Some(2)), "zzz"), Some((1, false)));
        assert_eq!(p(&Tags::default(), "x - 00 - Digital Love (2)"), Some((2, true)));
        assert_eq!(p(&Tags::default(), "Daft Punk - 02 - zzz"), Some((1, true)));
        assert_eq!(p(&Tags::default(), "zzz"), None);
        let single = [track(1, 1, "Papaoutai")];
        assert_eq!(pair(&Tags::default(), "Stromae - Papaoutai - 00 - Stromae - Papaoutai", &single), Some((0, true)));

        // One recording twice on a release: the disc and number say which, else the ID doesn't.
        let twice = [track(1, 4, "Song"), track(2, 7, "Song")].map(|x| Track { recording_id: "x".into(), ..x });
        let id = Tags { mb_recording_id: Some("x".into()), ..Tags::default() };
        assert_eq!(pair(&Tags { disc: Some(2), track: Some(7), ..id }, "zzz", &twice), Some((1, false)));
        let id = Tags { mb_recording_id: Some("x".into()), ..Tags::default() };
        assert_eq!(pair(&id, "zzz", &twice), None);
    }

    #[test]
    fn ambiguous_files_stay_unpaired() {
        let discs = [track(1, 3, "A"), track(2, 3, "B")];
        assert_eq!(pair(&tags("", Some(3)), "zzz", &discs), None);
        assert_eq!(pair(&Tags { disc: Some(2), ..tags("", Some(3)) }, "zzz", &discs), Some((1, false)));
        assert_eq!(pair(&Tags::default(), "03 zzz", &discs), None);

        let intros = [track(1, 1, "Intro"), track(1, 9, "Intro")];
        assert_eq!(pair(&tags("Intro", None), "Intro", &intros), None);
        assert_eq!(pair(&tags("Intro", Some(9)), "zzz", &intros), Some((1, false)));
        assert_eq!(pair(&Tags::default(), "09 - Intro", &intros), Some((1, true)));
        // A number that fits none of the equal titles doesn't hand the file to another title.
        let between = [track(1, 1, "Intro"), track(1, 5, "Other"), track(1, 9, "Intro")];
        assert_eq!(pair(&tags("Intro", Some(5)), "zzz", &between), None);

        let longest = [track(1, 1, "You"), track(1, 2, "Lying From You")];
        assert_eq!(pair(&Tags::default(), "04 - Lying From You", &longest), Some((1, true)));

        // A title without letters or digits names nothing.
        let dots = [track(1, 1, "..."), track(1, 2, "Song")];
        assert_eq!(pair(&tags("?", None), "zzz !", &dots), None);
    }

    /// On another edition the same number can be another song.
    #[test]
    fn a_number_alone_doesnt_pair_different_titles() {
        let p = |title: &str, track_title: &str| pair(&tags(title, Some(3)), "Kid A - 03 - zzz", &[track(1, 3, track_title)]);
        for (title, other) in [
            ("The National Anthem (BBC Radio One Evening Session 15/11/00)", "Morning Bell"),
            ("I'LL BE GONE (Vice Remix feat. Pusha T)", "Lies Greed Misery (Dirtyphonics remix)"),
            ("All In the Family (feat. Fred Durst)", "[silence]"),
            ("Milano", "You've Got a Friend"),
            ("The Bends", "The Tourist"),
        ] {
            assert_eq!(p(title, other), None, "{title}");
        }
        for (title, same) in [
            ("Roads Untraveled", "Roads Untravelled"),
            ("Caterina - Aeroplano", "Aeroplano"),
            ("Aerials", "Aerials / Arto"),
            ("Heavy (One More Light Live)", "Heavy"),
            ("Nord sud ovest est (Datura sonoro)", "Nord sud ovest est (Datura Sonora remix)"),
            // No real title.
            ("Track 03", "Morning Bell"),
            ("", "Morning Bell"),
        ] {
            assert_eq!(p(title, same), Some((0, false)), "{title}");
        }
    }

    /// The library's list leaves out what isn't worth a click per song; the album's page still shows it.
    #[test]
    fn the_library_lists_only_what_matters() {
        let daft = album("Daft Punk", "2001", false);
        let fine = || Tags {
            artist: Some("Daft Punk".into()),
            album_artist: Some("Daft Punk".into()),
            album: Some("Discovery".into()),
            disc: Some(1),
            year: Some("2001".into()),
            ..tags("Digital Love", Some(3))
        };
        let one_disc = [track(1, 3, "Digital Love")];
        let two_discs = [track(1, 3, "Digital Love"), track(2, 1, "Aerodynamic")];
        let matters = |t: &Tags, tracks: &[Track]| {
            let fields = suggest(t, "zzz", &daft, Some(&tracks[0]), false);
            assert!(!changed(&fields).is_empty());
            fields.iter().any(|f| f.matters(tracks.iter().any(|x| x.disc > 1)))
        };
        assert!(!matters(&fine(), &one_disc), "only IDs missing");
        assert!(!matters(&Tags { title: Some("digital love!".into()), ..fine() }, &one_disc));
        assert!(!matters(&Tags { year: Some("2021".into()), ..fine() }, &one_disc));
        assert!(!matters(&Tags { disc: None, ..fine() }, &one_disc));

        assert!(matters(&Tags { disc: None, ..fine() }, &two_discs));
        assert!(matters(&Tags { disc: Some(2), ..fine() }, &one_disc));
        assert!(matters(&Tags { year: None, ..fine() }, &one_disc));
        assert!(matters(&Tags { title: Some("Love".into()), ..fine() }, &one_disc));
        assert!(matters(&Tags { title: None, ..fine() }, &one_disc));
        assert!(matters(&Tags { artist: None, ..fine() }, &one_disc));
        assert!(matters(&Tags { track: None, ..fine() }, &one_disc));
        assert!(matters(&Tags { mb_release_group_id: Some("other".into()), ..fine() }, &one_disc));
    }

    #[test]
    fn reads_the_number_in_a_name() {
        assert_eq!(number_in_name("Linkin Park - Live in Texas - 00 - Linkin Park - Live in Texas - 01 - Linkin Park"), Some(1));
        assert_eq!(number_in_name("05 - 99 Problems"), Some(5));
        assert_eq!(number_in_name("03 Numb"), Some(3));
        assert_eq!(number_in_name("1-03 Numb"), Some(3));
        assert_eq!(number_in_name("Daft Punk - Discovery - 1-03 - Digital Love"), Some(3));
        assert_eq!(number_in_name("Stromae - Papaoutai - 00 - Stromae - Papaoutai"), None);
    }

    #[test]
    fn warns_when_the_length_is_off() {
        let mut t = track(1, 1, "a");
        assert_eq!(length_off(&t, Some(233)), None);
        assert_eq!(length_off(&t, Some(279)), Some(48));
        assert_eq!(length_off(&t, Some(0)), None);
        assert_eq!(length_off(&t, None), None);
        t.length_ms = Some(0);
        assert_eq!(length_off(&t, Some(279)), None);
    }

    fn album(artist: &str, year: &str, custom: bool) -> Album {
        Album { id: 1, mbid: "rg".into(), title: "Discovery".into(), artist: artist.into(), year: year.into(), custom }
    }

    fn changed(fields: &[Field]) -> Vec<&str> {
        fields.iter().filter(|f| f.changed()).map(|f| f.label).collect()
    }

    #[test]
    fn suggests_values() {
        let daft = album("Daft Punk", "2013", false);
        let one = track(1, 1, "One More Time");
        let fields = suggest(&Tags::default(), "zzz", &daft, Some(&one), false);
        let all = ["Title", "Artist", "Album artist", "Album", "Track", "Disc", "Year", "Recording ID", "Release group ID"];
        assert_eq!(changed(&fields), all);
        let new: Vec<_> = fields.iter().map(|f| f.new.as_str()).collect();
        assert_eq!(new, ["One More Time", "Daft Punk", "Daft Punk", "Discovery", "1", "1", "2013", "1-1", "rg"]);
        let names: Vec<_> = fields.iter().map(|f| (f.name, f.editable)).collect();
        let edit = ["title", "artist", "album_artist", "album", "track", "disc", "year"].map(|n| (n, true));
        assert_eq!(names, [&edit[..], &[("", false), ("", false)]].concat());

        let feat = Tags { artist: Some("Stromae feat. X".into()), ..Tags::default() };
        assert!(!changed(&suggest(&feat, "zzz", &daft, Some(&one), false)).contains(&"Artist"));
        let various = album("Various Artists", "2013", false);
        assert!(!changed(&suggest(&Tags::default(), "zzz", &various, Some(&one), false)).contains(&"Artist"));

        let stop = track(1, 1, "Don’t Stop");
        assert!(!changed(&suggest(&tags("Don't Stop", None), "zzz", &daft, Some(&stop), false)).contains(&"Title"));
        let love = track(1, 3, "Digital Love");
        assert!(changed(&suggest(&tags("digital love", None), "zzz", &daft, Some(&love), false)).contains(&"Title"));

        let fields = suggest(&Tags::default(), "a - 07 - b", &daft, None, false);
        assert_eq!(changed(&fields), ["Artist", "Album artist", "Album", "Track", "Year", "Release group ID"]);
        assert_eq!(fields[4].new, "7");
        // A tag's number outranks one guessed from the name.
        assert!(!changed(&suggest(&tags("", Some(4)), "a - 07 - b", &daft, None, false)).contains(&"Track"));

        let custom = suggest(&Tags::default(), "zzz", &album("Daft Punk", "2013", true), Some(&one), false);
        assert!(!changed(&custom).iter().any(|l| l.ends_with("ID")));
        let fields = suggest(&Tags::default(), "zzz", &daft, Some(&one), true);
        let typed = changed(&fields);
        assert!(!typed.contains(&"Recording ID") && typed.contains(&"Release group ID"));
        let undated = album("Daft Punk", "", false);
        assert!(!changed(&suggest(&Tags::default(), "zzz", &undated, Some(&one), false)).contains(&"Year"));
    }

    fn form(track: &str, disc: &str, year: &str) -> Accept {
        let [track, disc, year] = [track, disc, year].map(String::from);
        let empty = String::new;
        Accept {
            seen: empty(),
            song: empty(),
            title: empty(),
            artist: empty(),
            album_artist: empty(),
            album: empty(),
            track,
            disc,
            year,
            album_id: 1,
            ids: empty(),
        }
    }

    #[test]
    fn check_numbers_and_year() {
        for bad in ["0", "1000", "x"] {
            assert_eq!(check(&form(bad, "", "")), Err("Track and disc must be numbers from 1 to 999"));
            assert_eq!(check(&form("", bad, "")), Err("Track and disc must be numbers from 1 to 999"));
        }
        assert_eq!(check(&form("", "", "01")), Err("The year must have four digits"));
        assert_eq!(check(&form("", "", "")), Ok(()));
        assert_eq!(check(&form(" 3 ", "1", "2001")), Ok(()));
    }

    #[test]
    fn fills_in_the_typed_values() {
        let now = Tags { title: Some("Old\nname".into()), track: Some(3), ..Tags::default() };
        let mut fields = suggest(&now, "zzz", &album("Daft Punk", "2013", false), Some(&track(1, 4, "New")), false);
        // An emptied field, a line break the input dropped and a leading zero are no edits.
        fill(&mut fields, &Accept { title: "Oldname".into(), artist: " Me ".into(), ..form("03", "", "2001") });
        let new: Vec<_> = fields.iter().filter(|f| f.changed()).map(|f| (f.label, f.new.as_str())).collect();
        assert_eq!(new, [("Artist", "Me"), ("Year", "2001"), ("Recording ID", "1-4"), ("Release group ID", "rg")]);
    }

    fn temp_wav(name: &str) -> (std::path::PathBuf, String) {
        let dir = std::env::temp_dir().join(format!("zuppa-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.wav");
        write_wav(&p);
        (dir, p.to_str().unwrap().into())
    }

    fn title(new: &str) -> Vec<Field> {
        vec![Field { label: "Title", name: "title", now: String::new(), full: String::new(), new: new.into(), editable: true }]
    }

    #[test]
    fn write_saves_only_unchanged_files() {
        let (dir, p) = temp_wav("write");
        let seen = stamp(p.as_ref()).unwrap();
        let first = write(&p, &seen, &title("X"));
        let second = write(&p, &seen, &title("Y"));
        let after = library::read_tags(p.as_ref());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(first.unwrap().title.as_deref(), Some("X"));
        assert!(second.unwrap_err().to_string().contains("changed since"));
        assert_eq!(after.title.as_deref(), Some("X"));
    }

    #[test]
    fn write_leaves_the_torrents_copy() {
        let (dir, p) = temp_wav("torrent");
        let torrent = dir.join("torrent.wav");
        std::fs::hard_link(&p, &torrent).unwrap();
        let before = std::fs::read(&torrent).unwrap();
        let res = write(&p, &stamp(p.as_ref()).unwrap(), &title("X"));
        let after = std::fs::read(&torrent).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(res.unwrap().title.as_deref(), Some("X"));
        assert_eq!(before, after);
    }

    fn list(mbid: &str, tracks: Vec<Track>) -> Tracklist {
        Tracklist { album: Album { mbid: mbid.into(), ..album("Daft Punk", "", mbid.is_empty()) }, tracks, typed: vec![], failed: false }
    }

    /// After the page was opened, the song got another album, or the album or track got another ID.
    #[test]
    fn accept_refuses_ids_and_albums_not_shown() {
        let (dir, p) = temp_wav("moved");
        let file = File { id: 1, path: p.clone(), duration: None, album_id: 1 };
        let with_id = |id: &str| vec![Track { recording_id: id.into(), ..track(1, 1, "X") }];
        // What the page posts for a row made from `shown`.
        let post = |shown: &Tracklist, album_id| {
            let row = shown.row(&file, Some("1-1"));
            Accept { seen: row.seen.clone(), ids: row.ids(), song: "1-1".into(), title: "X".into(), album_id, ..form("", "", "") }
        };
        let before = std::fs::read(&p).unwrap();
        let shown = list("rg", with_id("rec"));
        let custom = list("", with_id("typed"));
        let refused = [
            shown.accept(&file, &post(&shown, 2)),
            // Two custom albums show the same: no IDs.
            custom.accept(&file, &post(&custom, 2)),
            list("other", with_id("rec")).accept(&file, &post(&shown, 1)),
            list("rg", with_id("other")).accept(&file, &post(&shown, 1)),
            // A custom album that became official.
            shown.accept(&file, &post(&custom, 1)),
        ];
        let after = std::fs::read(&p).unwrap();
        let (saved, tags) = shown.accept(&file, &post(&shown, 1));
        std::fs::remove_dir_all(&dir).unwrap();
        for (i, (row, tags)) in refused.iter().enumerate() {
            assert!(tags.is_none() && !row.saved && row.error.contains("changed since"), "case {i}: {}", row.error);
        }
        assert_eq!(before, after);
        assert!(saved.saved);
        let tags = tags.unwrap();
        assert_eq!((tags.mb_recording_id.as_deref(), tags.mb_release_group_id.as_deref()), (Some("rec"), Some("rg")));
    }

    /// A tag the form would refuse doesn't stop Accept, isn't rewritten, and is still shown.
    #[test]
    fn untouched_bad_numbers_are_kept() {
        let bad = Tags { track: Some(0), disc: Some(0), year: Some("99".into()), ..Tags::default() };
        let mut fields = suggest(&bad, "zzz", &album("Daft Punk", "", false), None, false);
        let input = |name| fields.iter().find(|f| f.name == name).unwrap().input();
        let posted = form(input("track"), input("disc"), input("year"));
        assert_eq!(check(&posted), Ok(()));
        fill(&mut fields, &posted);
        assert_eq!(changed(&fields), ["Release group ID"]);

        let (dir, p) = temp_wav("bad");
        let row = list("rg", vec![]).row(&File { id: 1, path: p, duration: None, album_id: 1 }, None);
        std::fs::remove_dir_all(&dir).unwrap();
        let html = SongRow { fields, ..row }.to_string();
        assert!(html.contains("Now: 0") && html.contains("Now: 99"));
        assert!(!html.contains(r#"value="0""#) && !html.contains(r#"value="99""#));
    }

    /// Accept replaces a whole tag, so "Now" shows all of it, also what Zuppa doesn't parse.
    #[test]
    fn now_shows_the_whole_overwritten_tag() {
        use lofty::{
            config::WriteOptions,
            prelude::*,
            tag::{ItemValue, Tag, TagItem, TagType},
        };
        let dir = std::env::temp_dir().join(format!("zuppa-now-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.flac");
        crate::library::tests::write_flac(&p);
        let mut tag = Tag::new(TagType::VorbisComments);
        tag.insert_text(ItemKey::TrackNumber, "A3".into());
        tag.insert_text(ItemKey::RecordingDate, "2013-05-02".into());
        for artist in ["Daft Punk", "Pharrell"] {
            tag.push(TagItem::new(ItemKey::TrackArtist, ItemValue::Text(artist.into())));
        }
        tag.save_to_path(&p, WriteOptions::default()).unwrap();
        let file = File { id: 1, path: p.to_str().unwrap().into(), duration: None, album_id: 1 };

        let same_year = Tracklist { album: album("Daft Punk", "2013", false), ..list("rg", vec![]) };
        let kept = same_year.row(&file, None);
        let year = Tracklist { album: album("Daft Punk", "2001", false), ..list("rg", vec![track(1, 3, "X")]) };
        let mut row = year.row(&file, Some("1-3"));
        row.fields[1].new = "Me".into();
        std::fs::remove_dir_all(&dir).unwrap();

        assert!(!changed(&kept.fields).iter().any(|l| ["Artist", "Track", "Year"].contains(l)));
        let html = kept.to_string();
        for now in ["A3", "2013-05-02", "Daft Punk; Pharrell"] {
            assert!(html.contains(&format!("Now: {now}</p>")), "{now} in {html}");
        }
        // "07" is only another way to write 7.
        let seven = Tags { track: Some(7), full: vec![("Track", "07".into())], ..Tags::default() };
        assert_eq!(suggest(&seven, "x", &same_year.album, None, false)[4].shown(), "7");
        let html = row.to_string();
        for now in ["A3", "2013-05-02", "Daft Punk; Pharrell"] {
            assert!(html.contains(&format!("Now: <del>{now}</del>")), "{now} in {html}");
        }
    }

    /// A pregap track is number 0, which the form refuses.
    #[test]
    fn numbers_below_1_are_not_suggested() {
        let daft = album("Daft Punk", "2013", false);
        let old = Tags { track: Some(5), disc: Some(1), ..Tags::default() };
        for now in [&old, &Tags::default()] {
            let fields = suggest(now, "07 zzz", &daft, Some(&track(0, 0, "Hidden")), false);
            assert!(changed(&fields).contains(&"Title"));
            assert!(!changed(&fields).iter().any(|l| ["Track", "Disc"].contains(l)));
        }
    }

    #[test]
    fn a_failed_album_is_named_and_the_next_one_loads() {
        let failed = Some((7, "Daft Punk".to_string(), "Discovery".to_string()));
        let html = Albums { card: None, failed, next: Some(4) }.to_string();
        assert!(html.contains("Discovery") && html.contains("Could not check this album"));
        assert!(html.contains("/library/retag/next?n=4") && !html.contains("last album"));
    }
}
