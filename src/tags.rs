//! Tags of artists and indexers: an indexer with tags is only searched for artists sharing one.
use sqlx::{PgConnection, PgPool};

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
}
