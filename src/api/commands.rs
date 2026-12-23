//! Lidarr's commands: refresh, scan and search.
use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
}

/// The artist's monitored, released albums without files.
pub(super) async fn missing_albums(db: &PgPool, artist: i64) -> sqlx::Result<Vec<i64>> {
    sqlx::query_scalar(
        "SELECT id FROM release_groups r WHERE artist_id = $1 AND monitored AND first_release_date <> '' AND first_release_date <= to_char(now(), 'YYYY-MM-DD')
           AND NOT EXISTS (SELECT 1 FROM files f WHERE f.release_group_id = r.id) ORDER BY id",
    )
    .bind(artist)
    .fetch_all(db)
    .await
}

/// Searches these albums in the background.
pub(super) fn search(db: PgPool, albums: Vec<i64>) {
    tokio::spawn(async move {
        for id in albums {
            if let Err(e) = crate::downloads::search_album_now(&db, id).await {
                tracing::warn!("searching album {id}: {e:#}");
            }
        }
    });
}
