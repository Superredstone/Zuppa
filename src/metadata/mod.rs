pub mod musicbrainz;
pub mod acoustid;
pub mod lidarr;

/// Settings key for the artist/album metadata source: "lidarr" (default) or "musicbrainz".
pub const SOURCE_KEY: &str = "metadata.source";

pub async fn use_lidarr(db: &sqlx::PgPool) -> Result<bool, sqlx::Error> {
    Ok(crate::library::setting(db, SOURCE_KEY).await?.as_deref() != Some("musicbrainz"))
}
