pub mod musicbrainz;
pub mod acoustid;
pub mod lidarr;

/// Settings key for the artist/album metadata source: "lidarr" (default) or "musicbrainz".
pub const SOURCE_KEY: &str = "metadata.source";

pub async fn use_lidarr(db: &sqlx::PgPool) -> Result<bool, sqlx::Error> {
    Ok(crate::library::setting(db, SOURCE_KEY).await?.as_deref() != Some("musicbrainz"))
}

/// First release date of a release group from the selected source.
pub async fn release_group_date(db: &sqlx::PgPool, mbid: &uuid::Uuid) -> anyhow::Result<String> {
    if use_lidarr(db).await? { lidarr::release_group_date(mbid).await } else { musicbrainz::release_group_date(mbid).await }
}

/// Tracklist of a release group from the selected source.
pub async fn tracklist(db: &sqlx::PgPool, release_group: &str) -> anyhow::Result<Vec<musicbrainz::Track>> {
    if use_lidarr(db).await? { lidarr::tracklist(release_group).await } else { musicbrainz::tracklist(release_group).await }
}

/// The selected source's name, for page text.
pub async fn source_name(db: &sqlx::PgPool) -> Result<&'static str, sqlx::Error> {
    Ok(if use_lidarr(db).await? { "Lidarr" } else { "MusicBrainz" })
}
