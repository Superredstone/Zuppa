pub mod acoustid;
pub mod musicbrainz;
pub mod skyhook;

/// Settings key for the artist/album metadata source: "skyhook" (default) or "musicbrainz".
pub const SOURCE_KEY: &str = "metadata.source";

pub async fn use_skyhook(db: &sqlx::PgPool) -> Result<bool, sqlx::Error> {
    Ok(crate::library::setting(db, SOURCE_KEY).await?.as_deref() != Some("musicbrainz"))
}

/// Artists matching `q` in the selected source.
pub async fn search_artists(db: &sqlx::PgPool, q: &str) -> anyhow::Result<Vec<musicbrainz::Artist>> {
    if use_skyhook(db).await? { skyhook::search_artists(q).await } else { musicbrainz::search_artists(q).await }
}

/// Official albums, EPs and singles whose title matches `q` in the selected source.
pub async fn search_albums(db: &sqlx::PgPool, q: &str) -> anyhow::Result<Vec<musicbrainz::AlbumHit>> {
    if use_skyhook(db).await? { skyhook::search_albums(q).await } else { musicbrainz::search_albums(q).await }
}

pub async fn artist(db: &sqlx::PgPool, mbid: &uuid::Uuid) -> anyhow::Result<musicbrainz::Artist> {
    if use_skyhook(db).await? { Ok(skyhook::artist(mbid).await?.0) } else { musicbrainz::artist(mbid).await }
}

/// One album by its ID; None when the source names no artist for it.
pub async fn album(db: &sqlx::PgPool, mbid: &uuid::Uuid) -> anyhow::Result<Option<musicbrainz::AlbumHit>> {
    if use_skyhook(db).await? { Ok(Some(skyhook::album(mbid).await?)) } else { musicbrainz::album(mbid).await }
}

/// Web links of an artist (streaming services, home page...) from the selected source.
pub async fn artist_links(db: &sqlx::PgPool, mbid: &uuid::Uuid) -> anyhow::Result<Vec<String>> {
    if use_skyhook(db).await? { skyhook::artist_links(mbid).await } else { musicbrainz::artist_links(mbid).await }
}

/// First release date of a release group from the selected source.
pub async fn release_group_date(db: &sqlx::PgPool, mbid: &uuid::Uuid) -> anyhow::Result<String> {
    if use_skyhook(db).await? { skyhook::release_group_date(mbid).await } else { musicbrainz::release_group_date(mbid).await }
}

/// Tracklist of a release group from the selected source.
pub async fn tracklist(db: &sqlx::PgPool, release_group: &str) -> anyhow::Result<Vec<musicbrainz::Track>> {
    if use_skyhook(db).await? { skyhook::tracklist(release_group).await } else { musicbrainz::tracklist(release_group).await }
}

/// The selected source's name, for page text.
pub async fn source_name(db: &sqlx::PgPool) -> Result<&'static str, sqlx::Error> {
    Ok(if use_skyhook(db).await? { "SkyHook" } else { "MusicBrainz" })
}
