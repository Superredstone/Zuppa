//! Artists, albums and songs added by hand, before MusicBrainz lists them. They sit in the usual tables with
//! `custom` set and a random UUID as `mbid`; `library::refresh` turns an album into the official one once listed.
use axum::{
    Form, Router,
    extract::State,
    response::{IntoResponse, Response},
    routing::post,
};
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    AppError, AppState,
    auth::User,
    library::{image_error, match_files},
};

pub fn routes() -> Router<AppState> {
    Router::new().route("/artists/custom", post(add_artist))
}

/// The trimmed text of a required field; None when blank.
fn required(s: &str) -> Option<&str> {
    Some(s.trim()).filter(|s| !s.is_empty())
}

fn hx_redirect(to: String) -> Response {
    ([("HX-Redirect", to)], "").into_response()
}

/// Marks an image as looked up and missing, so it is never requested; an uploaded one replaces it.
async fn no_image(tx: &mut sqlx::PgConnection, key: String) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO images (key) VALUES ($1)").bind(key).execute(tx).await?;
    Ok(())
}

#[derive(Deserialize)]
struct ArtistForm {
    name: String,
}

async fn add_artist(_: User, State(s): State<AppState>, Form(f): Form<ArtistForm>) -> Result<Response, AppError> {
    let Some(name) = required(&f.name) else { return Ok(image_error("Enter a name.")) };
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM artists WHERE norm_name(name) = norm_name($1) AND norm_name($1) <> '')")
            .bind(name)
            .fetch_one(&s.db)
            .await?;
    if exists {
        return Ok(image_error("An artist with this name is already in your library."));
    }
    let mbid = Uuid::new_v4();
    let mut tx = s.db.begin().await?;
    let id: i64 = sqlx::query_scalar("INSERT INTO artists (mbid, name, sort_name, custom) VALUES ($1, $2, $2, true) RETURNING id")
        .bind(mbid)
        .bind(name)
        .fetch_one(&mut *tx)
        .await?;
    no_image(&mut tx, format!("artist:{mbid}")).await?;
    tx.commit().await?;
    match_files(&s.db).await?;
    Ok(hx_redirect(format!("/artists/{id}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_trims_and_rejects_blank() {
        assert_eq!(required("  Sigur Rós "), Some("Sigur Rós"));
        assert_eq!(required("   "), None);
    }
}
