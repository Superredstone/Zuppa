//! Tags of artists and indexers: an indexer with tags is only searched for artists sharing one.
use axum::{
    Form, Router,
    extract::{Path, State},
    response::{IntoResponse, Redirect, Response},
    routing::post,
};
use sqlx::{PgConnection, PgPool};

use crate::{AppError, AppState, auth::User};

pub fn routes() -> Router<AppState> {
    Router::new().route("/artists/{id}/tags", post(save_artist))
}

#[derive(Clone, Copy)]
pub enum On {
    Artist,
    Indexer,
}

/// Replaces the tags of an artist or indexer.
pub async fn set(db: &mut PgConnection, on: On, id: i64, tags: &[i64]) -> sqlx::Result<()> {
    let (clear, add) = match on {
        On::Artist => ("DELETE FROM artist_tags WHERE artist_id = $1", "INSERT INTO artist_tags SELECT $1, unnest($2::bigint[]) ON CONFLICT DO NOTHING"),
        On::Indexer => ("DELETE FROM indexer_tags WHERE indexer_id = $1", "INSERT INTO indexer_tags SELECT $1, unnest($2::bigint[]) ON CONFLICT DO NOTHING"),
    };
    sqlx::query(clear).bind(id).execute(&mut *db).await?;
    sqlx::query(add).bind(id).bind(tags).execute(&mut *db).await?;
    Ok(())
}

/// Whether an artist or indexer has this tag.
pub async fn used(db: &PgPool, tag: i64) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM artist_tags WHERE tag_id = $1) OR EXISTS (SELECT 1 FROM indexer_tags WHERE tag_id = $1)")
        .bind(tag)
        .fetch_one(db)
        .await
}

/// Every tag as (id, label, ticked), by label.
pub async fn choices(db: &PgPool, ticked: &[i64]) -> sqlx::Result<Vec<(i64, String, bool)>> {
    sqlx::query_as("SELECT id, label, id = ANY($1) FROM tags ORDER BY label").bind(ticked).fetch_all(db).await
}

/// Tag ids of a form: the ticked `tags`, plus those named in `new_tags` (comma-separated), created when missing.
pub async fn from_form(db: &mut PgConnection, form: &[(String, String)]) -> sqlx::Result<Vec<i64>> {
    let ticked: Vec<i64> = form.iter().filter(|(n, _)| n == "tags").filter_map(|(_, v)| v.parse().ok()).collect();
    let new = form.iter().filter(|(n, _)| n == "new_tags").flat_map(|(_, v)| v.split(','));
    let new: Vec<String> = new.map(|l| l.trim().to_lowercase()).filter(|l| !l.is_empty()).collect();
    sqlx::query("INSERT INTO tags (label) SELECT DISTINCT unnest($1::text[]) ON CONFLICT DO NOTHING").bind(&new).execute(&mut *db).await?;
    sqlx::query_scalar("SELECT id FROM tags WHERE id = ANY($1) OR label = ANY($2) ORDER BY id").bind(ticked).bind(&new).fetch_all(db).await
}

async fn save_artist(_: User, State(s): State<AppState>, Path(id): Path<i64>, Form(form): Form<Vec<(String, String)>>) -> Result<Response, AppError> {
    let mut tx = s.db.begin().await?;
    // Locked, so that it can't be deleted before its tags are saved.
    let there: Option<i64> = sqlx::query_scalar("SELECT id FROM artists WHERE id = $1 FOR UPDATE").bind(id).fetch_optional(&mut *tx).await?;
    if there.is_none() {
        return Ok(Redirect::to("/artists").into_response());
    }
    let tags = from_form(&mut tx, &form).await?;
    set(&mut tx, On::Artist, id, &tags).await?;
    tx.commit().await?;
    Ok(Redirect::to(&format!("/artists/{id}")).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn migration_copies_pushed_tags(db: PgPool) {
        sqlx::raw_sql(
            r#"DROP TABLE indexer_tags;
               INSERT INTO tags (id, label) VALUES (1, 'rock');
               INSERT INTO indexers (id, name, url, prowlarr) VALUES
                   (1, 'a', 'x', '{"tags":[1,999]}'), (2, 'b', 'x', '{"tags":null}'), (3, 'c', 'x', NULL);"#,
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!("../migrations/0038_indexer_tags.sql")).execute(&db).await.unwrap();
        let rows: Vec<(i64, i64)> = sqlx::query_as("SELECT indexer_id, tag_id FROM indexer_tags").fetch_all(&db).await.unwrap();
        assert_eq!(rows, [(1, 1)]);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn form_tags(db: PgPool) {
        sqlx::query("INSERT INTO tags (label) VALUES ('a, b')").execute(&db).await.unwrap();
        let form = [("tags", "1"), ("tags", "999"), ("tags", "x"), ("new_tags", " Rock, ,rock,Jazz ")].map(|(k, v)| (k.to_owned(), v.to_owned()));
        let ids = from_form(&mut db.acquire().await.unwrap(), &form).await.unwrap();
        let all = choices(&db, &ids[..1]).await.unwrap();
        assert_eq!(all.iter().map(|(_, l, _)| l.as_str()).collect::<Vec<_>>(), ["a, b", "jazz", "rock"]);
        let mut expected: Vec<i64> = all.iter().map(|t| t.0).collect();
        expected.sort_unstable();
        assert_eq!(ids, expected);
        assert_eq!(all.iter().map(|t| t.2).collect::<Vec<_>>(), [true, false, false]);
    }
}
