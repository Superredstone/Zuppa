//! Tags of artists and indexers: an indexer with tags is only searched for artists sharing one.
use askama::Template;
use axum::{
    Form, Router,
    extract::{Path, State},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use sqlx::{PgConnection, PgPool};

use crate::{
    AppError, AppState,
    auth::User,
    custom::{answer, refuse},
    render, theme,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/artists/selected/tags", post(tag_selected))
        .route("/artists/{id}/tags", post(save_artist))
        .route("/settings/tags", get(page))
        .route("/settings/tags/{id}/edit", post(edit))
        .route("/settings/tags/{id}/delete", post(delete))
}

#[derive(Clone, Copy)]
pub enum On {
    Artist,
    Indexer,
    RootFolder,
}

/// Replaces the tags of an artist, indexer or root folder.
pub async fn set(db: &mut PgConnection, on: On, id: i64, tags: &[i64]) -> sqlx::Result<()> {
    let (clear, add) = match on {
        On::Artist => ("DELETE FROM artist_tags WHERE artist_id = $1", "INSERT INTO artist_tags SELECT $1, unnest($2::bigint[]) ON CONFLICT DO NOTHING"),
        On::Indexer => ("DELETE FROM indexer_tags WHERE indexer_id = $1", "INSERT INTO indexer_tags SELECT $1, unnest($2::bigint[]) ON CONFLICT DO NOTHING"),
        On::RootFolder => {
            ("DELETE FROM root_folder_tags WHERE root_folder_id = $1", "INSERT INTO root_folder_tags SELECT $1, unnest($2::bigint[]) ON CONFLICT DO NOTHING")
        }
    };
    sqlx::query(clear).bind(id).execute(&mut *db).await?;
    sqlx::query(add).bind(id).bind(tags).execute(&mut *db).await?;
    Ok(())
}

/// Whether an artist, indexer or root folder has this tag.
pub async fn used(db: &PgPool, tag: i64) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM artist_tags WHERE tag_id = $1) OR EXISTS (SELECT 1 FROM indexer_tags WHERE tag_id = $1)
             OR EXISTS (SELECT 1 FROM root_folder_tags WHERE tag_id = $1)",
    )
    .bind(tag)
    .fetch_one(db)
    .await
}

/// Every tag as (id, label, ticked), by label.
pub async fn choices(db: &PgPool, ticked: &[i64]) -> sqlx::Result<Vec<(i64, String, bool)>> {
    sqlx::query_as("SELECT id, label, id = ANY($1) FROM tags ORDER BY label").bind(ticked).fetch_all(db).await
}

/// Every tag as (id, label, color), by label.
pub async fn colored(db: &PgPool) -> sqlx::Result<Vec<(i64, String, String)>> {
    sqlx::query_as("SELECT id, label, color FROM tags ORDER BY label").fetch_all(db).await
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

/// Adds the form's tags to the artists in `ids`, or with `action` = "remove" takes the ticked ones off; other tags stay.
async fn tag_selected(_: User, State(s): State<AppState>, Form(mut form): Form<Vec<(String, String)>>) -> Result<Response, AppError> {
    let field = |name: &str| form.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str()).unwrap_or_default();
    let ids = crate::library::id_list(field("ids"));
    let sql = match field("action") {
        "add" => "INSERT INTO artist_tags SELECT a.id, t FROM artists a, unnest($2::bigint[]) t WHERE a.id = ANY($1) ON CONFLICT DO NOTHING",
        "remove" => {
            // A new tag is on no artist, so don't create it.
            form.retain(|(n, _)| n != "new_tags");
            "DELETE FROM artist_tags WHERE artist_id = ANY($1) AND tag_id = ANY($2)"
        }
        _ => return answer(refuse("Choose whether to add or remove the tags.")),
    };
    let mut tx = s.db.begin().await?;
    let tags = from_form(&mut tx, &form).await?;
    if tags.is_empty() {
        return answer(refuse("Pick at least one tag."));
    }
    sqlx::query(sql).bind(&ids).bind(&tags).execute(&mut *tx).await?;
    tx.commit().await?;
    answer(Ok("/artists".into()))
}

#[derive(sqlx::FromRow)]
struct TagRow {
    id: i64,
    label: String,
    /// `#rrggbb`, or empty for none.
    color: String,
    artists: i64,
    /// Names.
    indexers: Vec<String>,
    /// Names.
    root_folders: Vec<String>,
}

#[derive(Template)]
#[template(path = "settings_tags.html")]
struct TagsPage {
    user: Option<User>,
    tags: Vec<TagRow>,
}

async fn page(user: User, State(s): State<AppState>) -> Result<Response, AppError> {
    let tags = sqlx::query_as(
        "SELECT id, label, color, (SELECT count(*) FROM artist_tags WHERE tag_id = t.id) AS artists,
                ARRAY(SELECT i.name FROM indexers i JOIN indexer_tags x ON x.indexer_id = i.id WHERE x.tag_id = t.id ORDER BY i.name) AS indexers,
                ARRAY(SELECT r.name FROM root_folders r JOIN root_folder_tags x ON x.root_folder_id = r.id WHERE x.tag_id = t.id ORDER BY r.name) AS root_folders
         FROM tags t ORDER BY label",
    )
    .fetch_all(&s.db)
    .await?;
    render(TagsPage { user: Some(user), tags })
}

/// Renames a tag; whether it exists. Another tag with this label is a unique violation.
pub async fn rename(db: &PgPool, id: i64, label: &str) -> sqlx::Result<bool> {
    let done = sqlx::query("UPDATE tags SET label = $2 WHERE id = $1").bind(id).bind(label).execute(db).await?;
    Ok(done.rows_affected() > 0)
}

#[derive(serde::Deserialize)]
struct EditForm {
    label: String,
    /// Ticked to use `color`; a color input always sends one.
    colored: Option<String>,
    color: String,
}

async fn edit(_: User, State(s): State<AppState>, Path(id): Path<i64>, Form(f): Form<EditForm>) -> Result<Response, AppError> {
    let label = f.label.trim().to_lowercase();
    let color = if f.colored.is_some() { theme::hex(&f.color) } else { Some(String::new()) };
    answer(if label.is_empty() {
        refuse("Give the tag a name.")
    } else if color.is_none() {
        refuse("Pick a color like #1e1e2e.")
    } else {
        match sqlx::query("UPDATE tags SET label = $2, color = $3 WHERE id = $1").bind(id).bind(&label).bind(&color).execute(&s.db).await {
            Ok(_) => Ok("/settings/tags".into()),
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => refuse("Another tag has that name."),
            Err(e) => Err(e.into()),
        }
    })
}

/// Deletes a tag, also from the artists, indexers and root folders that have it.
async fn delete(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    sqlx::query("DELETE FROM tags WHERE id = $1").bind(id).execute(&s.db).await?;
    Ok(Redirect::to("/settings/tags").into_response())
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

    /// Tag 1 on an artist, 2 on an indexer, 3 unused.
    async fn add_tags(db: &PgPool) {
        sqlx::raw_sql(
            "INSERT INTO tags (id, label) VALUES (1, 'on artist'), (2, 'on indexer'), (3, 'unused');
             INSERT INTO artists (id, mbid, name, sort_name) VALUES (1, gen_random_uuid(), 'A', 'A');
             INSERT INTO indexers (id, name, url) VALUES (1, 'I', 'x');
             INSERT INTO artist_tags VALUES (1, 1);
             INSERT INTO indexer_tags VALUES (1, 2);",
        )
        .execute(db)
        .await
        .unwrap();
    }

    fn user() -> User {
        User { username: "u".into() }
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn tagging_selected_artists_keeps_their_other_tags(db: PgPool) {
        add_tags(&db).await;
        // The rows above set their ids by hand, so new tags would get the same ones.
        sqlx::raw_sql(
            "INSERT INTO artists (id, mbid, name, sort_name) VALUES (2, gen_random_uuid(), 'B', 'B'), (3, gen_random_uuid(), 'C', 'C');
                       SELECT setval(pg_get_serial_sequence('tags', 'id'), 100);",
        )
        .execute(&db)
        .await
        .unwrap();
        // (action, ticked tag, new tag, whether it is accepted, every artist's tags afterwards); 99 is no artist.
        for (action, tag, new, ok, after) in [
            ("add", "3", "Rock", true, ["on artist,rock,unused", "rock,unused", ""]),
            ("remove", "3", "jazz", true, ["on artist,rock", "rock", ""]),
            ("remove", "", "rock", false, ["on artist,rock", "rock", ""]),
            ("", "3", "", false, ["on artist,rock", "rock", ""]),
        ] {
            let form = [("ids", "2,1,99"), ("action", action), ("tags", tag), ("new_tags", new)].map(|(k, v)| (k.to_owned(), v.to_owned()));
            let Ok(res) = tag_selected(user(), State(AppState { db: db.clone() }), Form(form.to_vec())).await else { panic!("{action} failed") };
            assert_eq!(res.headers().contains_key("HX-Redirect"), ok, "{action} {tag}");
            let tags: Vec<String> = sqlx::query_scalar(
                "SELECT coalesce((SELECT string_agg(t.label, ',' ORDER BY t.label) FROM artist_tags x JOIN tags t ON t.id = x.tag_id WHERE x.artist_id = a.id), '')
                 FROM artists a ORDER BY id",
            )
            .fetch_all(&db)
            .await
            .unwrap();
            assert_eq!(tags, after, "{action} {tag}");
        }
        let jazz: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM tags WHERE label = 'jazz')").fetch_one(&db).await.unwrap();
        assert!(!jazz);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn page_names_the_root_folders_of_a_tag(db: PgPool) {
        add_tags(&db).await;
        sqlx::raw_sql("INSERT INTO root_folders (id, name, path) VALUES (9, 'Two', '/two'); INSERT INTO root_folder_tags VALUES (9, 3);")
            .execute(&db)
            .await
            .unwrap();
        let Ok(res) = page(user(), State(AppState { db })).await else { panic!("page failed") };
        let html = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let html = std::str::from_utf8(&html).unwrap();
        assert!(html.contains("<td>Two</td>"));
        assert!(
            html.contains("Delete unused? It is taken off every artist, indexer and root folder that has it. Artists added to Two later no longer get it.")
        );
        // The other tags are on no root folder.
        assert_eq!(html.matches("later no longer get it").count(), 1);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn deleting_takes_a_tag_off_everything(db: PgPool) {
        add_tags(&db).await;
        for id in [1, 2] {
            assert!(delete(user(), State(AppState { db: db.clone() }), Path(id)).await.is_ok());
        }
        let left: Vec<i64> = sqlx::query_scalar("SELECT id FROM tags").fetch_all(&db).await.unwrap();
        let uses: i64 = sqlx::query_scalar("SELECT (SELECT count(*) FROM artist_tags) + (SELECT count(*) FROM indexer_tags)").fetch_one(&db).await.unwrap();
        assert_eq!((left, uses), (vec![3], 0));
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn editing_cleans_the_label_and_refuses_bad_values(db: PgPool) {
        add_tags(&db).await;
        // (new name, new color, whether it is accepted, the label and color afterwards)
        for (name, color, ok, after) in [
            (" Rock ", "#3366CC", true, ("rock", "#3366cc")),
            ("Unused", "#ffffff", false, ("rock", "#3366cc")),
            ("  ", "#ffffff", false, ("rock", "#3366cc")),
            ("jazz", "red;x:y", false, ("rock", "#3366cc")),
            ("ROCK", "", true, ("rock", "")),
        ] {
            let id = 1;
            let form = Form(EditForm { label: name.into(), colored: (!color.is_empty()).then(|| "true".into()), color: color.into() });
            let Ok(res) = edit(user(), State(AppState { db: db.clone() }), Path(id), form).await else { panic!("{name} failed") };
            assert_eq!(res.headers().contains_key("HX-Redirect"), ok, "{name}");
            let (label, color): (String, String) = sqlx::query_as("SELECT label, color FROM tags WHERE id = $1").bind(id).fetch_one(&db).await.unwrap();
            assert_eq!((label.as_str(), color.as_str()), after, "{name}");
        }
    }
}
