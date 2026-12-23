//! Sources of similar artists and top songs.
//!
//! Adding one: a file with `KEY`, `LABEL` and `similar`, an entry in `SOURCES` and an arm in `fetch` (and in `top_songs`, if it has them). Every
//! source's answers are stored apart (`similar_artists.source`) and ranked together by `suggestions`.
use sqlx::PgPool;
use uuid::Uuid;

mod deezer;

/// (key stored in the database, name shown)
pub const SOURCES: &[(&str, &str)] = &[(deezer::KEY, deezer::LABEL)];

pub struct Similar {
    pub mbid: Uuid,
    pub name: String,
}

/// Artists similar to `mbid`, most similar first; empty when the source doesn't know the artist.
pub async fn fetch(source: &str, db: &PgPool, mbid: &Uuid) -> anyhow::Result<Vec<Similar>> {
    match source {
        deezer::KEY => deezer::similar(db, mbid).await,
        other => anyhow::bail!("Unknown source of similar artists: {other}"),
    }
}

/// A song with the title of the album the source has it on.
pub struct Song {
    pub title: String,
    pub album: String,
}

/// The artist's most played songs, first one first; empty when the source has none.
pub async fn top_songs(source: &str, db: &PgPool, mbid: &Uuid) -> anyhow::Result<Vec<Song>> {
    match source {
        deezer::KEY => deezer::top_songs(db, mbid).await,
        _ => Ok(Vec::new()),
    }
}
