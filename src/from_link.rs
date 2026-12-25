//! "Add from link" on an album's page: downloads the song or album a pasted YouTube link points to.
use askama::Template;
use axum::{
    Form, Router,
    extract::{Path, State},
    response::Response,
    routing::{get, post},
};
use serde::Deserialize;
use sqlx::PgPool;

use crate::{
    AppError, AppState,
    auth::User,
    library, render,
    sources::{
        ClientRow,
        torznab::{mentions, words},
        ytdlp::{self, Target},
    },
};

pub fn routes() -> Router<AppState> {
    Router::new().route("/albums/{id}/link", get(modal)).route("/albums/{id}/link/check", post(check)).route("/albums/{id}/link/download", post(download))
}

#[derive(Template)]
#[template(path = "from_link.html")]
struct Modal {
    id: i64,
    /// Whether a yt-dlp client is enabled.
    ready: bool,
}

async fn client(db: &PgPool) -> sqlx::Result<Option<i64>> {
    Ok(ClientRow::enabled(db).await?.into_iter().find(|c| c.kind == "ytdlp").map(|c| c.id))
}

async fn modal(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    render(Modal { id, ready: client(&s.db).await?.is_some() })
}

/// A song of the album, as a choice for what the link is.
struct Choice {
    link: String,
    label: String,
    selected: bool,
}

struct Preview {
    found: ytdlp::Found,
    /// The download's name.
    title: String,
    /// Empty for an album.
    songs: Vec<Choice>,
    /// For an album.
    link: String,
}

#[derive(Template)]
#[template(path = "from_link_preview.html")]
struct PreviewPart {
    id: i64,
    result: Result<Preview, String>,
}

#[derive(Deserialize)]
struct LinkForm {
    url: String,
}

/// htmx fragment: what the link points to, with a Download button.
async fn check(_: User, State(s): State<AppState>, Path(id): Path<i64>, Form(f): Form<LinkForm>) -> Result<Response, AppError> {
    let result = preview(&s.db, id, &f.url).await.map_err(|e| format!("{e:#}"));
    render(PreviewPart { id, result })
}

async fn preview(db: &PgPool, album: i64, url: &str) -> anyhow::Result<Preview> {
    let Some(client) = client(db).await? else { anyhow::bail!("Add a yt-dlp download client first.") };
    let target = ytdlp::read_url(url).map_err(anyhow::Error::msg)?;
    let mut songs = Vec::new();
    if let Target::Song(video) = &target {
        let mbid: String = sqlx::query_scalar("SELECT mbid::text FROM release_groups WHERE id = $1").bind(album).fetch_one(db).await?;
        let tracks = library::cached_tracklist(db, album, &mbid).await?;
        anyhow::ensure!(!tracks.is_empty(), "This album has no songs listed. Add the song with “Add song” first, then its link here.");
        let have: Vec<(i32, i32)> =
            sqlx::query_as("SELECT coalesce(disc, 1), track FROM files WHERE release_group_id = $1 AND track IS NOT NULL").bind(album).fetch_all(db).await?;
        let discs = tracks.iter().any(|t| t.disc > 1);
        songs.extend(tracks.iter().map(|t| {
            let disc = if discs { format!("Disc {}, ", t.disc) } else { String::new() };
            let there = if have.contains(&(t.disc, t.position)) { " (already in your library)" } else { "" };
            Choice { link: ytdlp::song_link(client, video, t.disc, t.position), label: format!("{disc}{}. {}{there}", t.position, t.title), selected: false }
        }));
        let found = ytdlp::look(&target).await?;
        if let Some(i) = matching(&found.title, tracks.iter().map(|t| t.title.as_str())) {
            songs[i].selected = true;
        }
        return Ok(Preview { title: format!("{} - {} [AAC]", found.artist, found.title), found, songs, link: String::new() });
    }
    let found = ytdlp::look(&target).await?;
    Ok(Preview { title: found.release_title(), link: ytdlp::album_link(client, &found.id), found, songs })
}

/// The song a video's title names: the same title, else the longest one it mentions ("Artist - Song (Official Video)").
fn matching<'a>(title: &str, songs: impl Iterator<Item = &'a str> + Clone) -> Option<usize> {
    let same = songs.clone().position(|s| words(s) == words(title));
    same.or_else(|| songs.enumerate().filter(|(_, s)| words(s).trim() != "" && mentions(title, s)).max_by_key(|(_, s)| s.len()).map(|(i, _)| i))
}

#[derive(Deserialize)]
struct DownloadForm {
    link: String,
    title: String,
}

#[derive(Template)]
#[template(
    source = r#"{% match error %}{% when Some with (e) %}<div class="notification is-danger" role="alert">{{ e }}</div>{% when None %}<div class="notification is-success" role="status">Download started. It is added to the album when it finishes. <a href="/downloads">See Downloads</a></div>{% endmatch %}"#,
    ext = "html"
)]
struct Sent {
    error: Option<String>,
}

async fn download(_: User, State(s): State<AppState>, Path(id): Path<i64>, Form(f): Form<DownloadForm>) -> Result<Response, AppError> {
    let sent = match ytdlp::parse_link(&f.link) {
        Some(_) => library::send(&s.db, id, &f.title, &f.link).await,
        None => Err(anyhow::anyhow!("Pick a song first.")),
    };
    render(Sent { error: sent.err().map(|e| format!("{e:#}")) })
}

#[cfg(test)]
mod tests {
    #[test]
    fn matches_the_named_song() {
        let songs = ["Nude", "15 Step", "15 Step (live)", "???"];
        let m = |t: &str| super::matching(t, songs.into_iter());
        assert_eq!(m("15 step"), Some(1));
        assert_eq!(m("Radiohead - 15 Step (Live) (Official Video)"), Some(2));
        assert_eq!(m("Radiohead - Nude"), Some(0));
        assert_eq!(m("Denuded"), None);
        assert_eq!(m("Creep"), None);
    }
}
