//! Metadata profiles, which say what release types an artist's monitoring can pick, and the pickers of the dialogs.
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
    library::{SECONDARY_TYPES, TYPES, set_setting},
    render,
    root_folders::Root,
};

pub fn routes() -> Router<AppState> {
    Router::new().route("/settings/metadata", get(page)).route("/settings/metadata/new", post(new)).route("/settings/metadata/{id}/{action}", post(edit))
}

/// Id of the metadata profile new artists get; `default_metadata_profile()` in SQL reads it.
const DEFAULT: &str = "monitor.profile";

/// The profiles a dialog offers, as (id, name), and the root folders with what it opens on for a new artist.
pub struct Choices {
    pub quality: Vec<(i64, String)>,
    pub metadata: Vec<(i64, String)>,
    pub roots: Vec<Root>,
}

impl Choices {
    pub async fn load(db: &PgPool) -> sqlx::Result<Self> {
        Ok(Self {
            quality: sqlx::query_as("SELECT id, name FROM quality_profiles ORDER BY id").fetch_all(db).await?,
            metadata: sqlx::query_as("SELECT id, name FROM metadata_profiles ORDER BY id").fetch_all(db).await?,
            roots: crate::root_folders::all(db).await?,
        })
    }
}

/// The profile and root folder fields of a form, as text because they are flattened into others; absent, empty or unknown keeps the artist's.
#[derive(Deserialize, Default, Clone)]
pub struct Picked {
    #[serde(default)]
    pub quality_profile: String,
    #[serde(default)]
    pub metadata_profile: String,
    #[serde(default)]
    pub root_folder: String,
    /// Checkbox: present only when ticked.
    pub move_files: Option<String>,
}

impl Picked {
    /// The root folder; None to keep it, or to find one for a new artist.
    pub fn root(&self) -> Option<i64> {
        self.root_folder.parse().ok()
    }

    /// Whether the user asked to see the preview that moves the files along.
    pub fn moves(&self) -> bool {
        self.move_files.is_some() && self.root().is_some()
    }

    pub async fn save(&self, db: &mut sqlx::PgConnection, artist: i64) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE artists SET quality_profile_id = coalesce((SELECT id FROM quality_profiles WHERE id = $2), quality_profile_id),
                    metadata_profile_id = coalesce((SELECT id FROM metadata_profiles WHERE id = $3), metadata_profile_id),
                    root_folder_id = coalesce((SELECT id FROM root_folders WHERE id = $4), root_folder_id) WHERE id = $1",
        )
        .bind(artist)
        .bind(self.quality_profile.parse::<i64>().ok())
        .bind(self.metadata_profile.parse::<i64>().ok())
        .bind(self.root())
        .execute(db)
        .await
        .map(drop)
    }
}

#[derive(sqlx::FromRow)]
struct Profile {
    id: i64,
    name: String,
    types: Vec<String>,
    exclude: Vec<String>,
    is_default: bool,
    /// Artists using it.
    artists: i64,
    /// Root folders giving it to new artists.
    root_folders: i64,
}

/// Checkboxes of one list: its label, the action that switches them, and (name, checked).
type Boxes = (&'static str, &'static str, Vec<(&'static str, bool)>);

impl Profile {
    /// Every type, then every label that can be skipped.
    fn boxes(&self) -> [Boxes; 2] {
        let ticks = |all: &[&'static str], on: &[String]| all.iter().map(|t| (*t, on.iter().any(|o| o == t))).collect();
        [("Monitor", "type", ticks(TYPES, &self.types)), ("Skip", "skip", ticks(SECONDARY_TYPES, &self.exclude))]
    }
}

#[derive(Template)]
#[template(path = "settings_metadata.html")]
struct Page {
    user: Option<User>,
    profiles: Vec<Profile>,
}

#[derive(Template)]
#[template(path = "settings_metadata_list.html")]
struct List {
    profiles: Vec<Profile>,
}

async fn profiles(db: &PgPool) -> sqlx::Result<Vec<Profile>> {
    sqlx::query_as(
        "SELECT id, name, types, exclude, id = default_metadata_profile() AS is_default,
                (SELECT count(*) FROM artists WHERE metadata_profile_id = p.id) AS artists,
                (SELECT count(*) FROM root_folders WHERE metadata_profile_id = p.id) AS root_folders
         FROM metadata_profiles p ORDER BY id",
    )
    .fetch_all(db)
    .await
}

async fn page(user: User, State(s): State<AppState>) -> Result<Response, AppError> {
    render(Page { user: Some(user), profiles: profiles(&s.db).await? })
}

/// A copy of the default one, under the first free name.
async fn new(_: User, State(s): State<AppState>) -> Result<Response, AppError> {
    sqlx::query(
        "INSERT INTO metadata_profiles (name, types, exclude)
         SELECT (SELECT n FROM (SELECT 1 AS i, 'New profile' AS n UNION ALL SELECT i, 'New profile ' || i FROM generate_series(2, 1000) i) x
                 WHERE n NOT IN (SELECT name FROM metadata_profiles) ORDER BY i LIMIT 1), types, exclude
         FROM metadata_profiles WHERE id = default_metadata_profile()",
    )
    .execute(&s.db)
    .await?;
    render(List { profiles: profiles(&s.db).await? })
}

#[derive(Deserialize)]
struct EditForm {
    /// The new name, or the type to switch.
    #[serde(default)]
    name: String,
}

/// Every click saves at once and returns the refreshed list.
async fn edit(_: User, State(s): State<AppState>, Path((id, action)): Path<(i64, String)>, Form(f): Form<EditForm>) -> Result<Response, AppError> {
    let name = f.name.trim();
    let sql = match action.as_str() {
        "rename" if !name.is_empty() => "UPDATE metadata_profiles SET name = $2 WHERE id = $1 AND NOT EXISTS (SELECT 1 FROM metadata_profiles WHERE name = $2)",
        "type" if TYPES.contains(&name) => {
            "UPDATE metadata_profiles SET types = CASE WHEN $2 = ANY(types) THEN array_remove(types, $2) ELSE types || $2 END WHERE id = $1"
        }
        "skip" if SECONDARY_TYPES.contains(&name) => {
            "UPDATE metadata_profiles SET exclude = CASE WHEN $2 = ANY(exclude) THEN array_remove(exclude, $2) ELSE exclude || $2 END WHERE id = $1"
        }
        // One in use or for new artists stays; `$2` only keeps the parameters alike.
        "delete" => {
            "DELETE FROM metadata_profiles p WHERE id = $1 AND $2::text IS NOT NULL AND id <> default_metadata_profile()
               AND NOT EXISTS (SELECT 1 FROM artists WHERE metadata_profile_id = p.id)
               AND NOT EXISTS (SELECT 1 FROM root_folders WHERE metadata_profile_id = p.id)"
        }
        _ => "",
    };
    if action == "use" {
        set_setting(&s.db, DEFAULT, &id.to_string()).await?;
    } else if !sql.is_empty() {
        sqlx::query(sql).bind(id).bind(name).execute(&s.db).await?;
    }
    render(List { profiles: profiles(&s.db).await? })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn migration_turns_filters_into_profiles(db: PgPool) {
        sqlx::raw_sql(
            "ALTER TABLE artists DROP COLUMN quality_profile_id, DROP COLUMN metadata_profile_id,
                 ADD COLUMN monitor_types TEXT[], ADD COLUMN exclude_secondary TEXT[];
             DROP FUNCTION default_quality_profile; DROP FUNCTION default_metadata_profile; DROP TABLE metadata_profiles CASCADE;
             INSERT INTO settings VALUES ('monitor.types', 'EP,Album'), ('monitor.exclude', '') ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value;
             INSERT INTO settings SELECT 'search.profile', max(id) FROM quality_profiles ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value;
             INSERT INTO artists (mbid, name, sort_name, monitor_types, exclude_secondary) VALUES
                 (gen_random_uuid(), 'follows', '1', NULL, NULL), (gen_random_uuid(), 'same', '2', '{Album,EP}', '{}'),
                 (gen_random_uuid(), 'own', '3', '{Album}', '{Live,Demo}'), (gen_random_uuid(), 'own too', '4', '{Album}', '{Demo,Live}'),
                 (gen_random_uuid(), 'none', '5', '{}', '{}'), (gen_random_uuid(), 'half', '6', NULL, '{Live}');",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!("../migrations/0041_artist_profiles.sql")).execute(&db).await.unwrap();
        let rows: Vec<(String, bool)> = sqlx::query_as(
            "SELECT p.name, a.quality_profile_id = (SELECT max(id) FROM quality_profiles) FROM artists a JOIN metadata_profiles p ON p.id = a.metadata_profile_id
             ORDER BY a.sort_name",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        let names = ["Standard", "Standard", "Album without Demo, Live", "Album without Demo, Live", "No types", "Album, EP without Live"];
        assert_eq!(rows, names.map(|n| (n.to_owned(), true)));
        assert_eq!(profiles(&db).await.unwrap()[0].types, ["EP", "Album"]);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn editing_profiles(db: PgPool) {
        let user = || User { username: "u".into() };
        let send = async |id: i64, action: &str, name: &str| {
            let form = Form(EditForm { name: name.into() });
            assert!(edit(user(), State(AppState { db: db.clone() }), Path((id, action.into())), form).await.is_ok());
        };
        for _ in 0..2 {
            assert!(new(user(), State(AppState { db: db.clone() })).await.is_ok());
        }
        let all = profiles(&db).await.unwrap();
        assert_eq!(all.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["Standard", "New profile", "New profile 2"]);
        let (first, second) = (all[0].id, all[1].id);
        for (action, name) in
            [("type", "Single"), ("skip", "Live"), ("skip", "Demo"), ("skip", "Live"), ("type", "bogus"), ("rename", "Standard"), ("rename", " ")]
        {
            send(second, action, name).await;
        }
        let p = profiles(&db).await.unwrap().remove(1);
        assert_eq!((p.name.as_str(), p.types, p.exclude), ("New profile", vec!["Album".to_owned(), "EP".into()], vec!["Demo".to_owned()]));
        send(second, "use", "").await;
        sqlx::query("INSERT INTO artists (mbid, name, sort_name) VALUES (gen_random_uuid(), 'A', 'A')").execute(&db).await.unwrap();
        // Used by an artist, then also the default for new ones: both stay.
        send(second, "delete", "").await;
        send(first, "use", "").await;
        send(second, "delete", "").await;
        send(first, "delete", "").await;
        send(all[2].id, "delete", "").await;
        let left: Vec<_> = profiles(&db).await.unwrap().iter().map(|p| (p.id, p.artists, p.is_default)).collect();
        assert_eq!(left, [(first, 0, true), (second, 1, false)]);
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn a_metadata_profile_of_a_root_folder_stays(db: PgPool) {
        let state = || State(AppState { db: db.clone() });
        let user = || User { username: "u".into() };
        assert!(new(user(), state()).await.is_ok());
        let id = profiles(&db).await.unwrap()[1].id;
        let delete = async || {
            assert!(edit(user(), state(), Path((id, "delete".into())), Form(EditForm { name: String::new() })).await.is_ok());
            List { profiles: profiles(&db).await.unwrap() }
        };
        sqlx::query("INSERT INTO root_folders (name, path, metadata_profile_id) VALUES ('Two', '/two', $1)").bind(id).execute(&db).await.unwrap();
        let list = delete().await;
        assert_eq!(list.profiles.iter().find(|p| p.id == id).map(|p| p.root_folders), Some(1));
        let html = list.render().unwrap();
        assert!(html.contains("and 1 root folder.") && !html.contains(&format!("/{id}/delete")));
        sqlx::query("UPDATE root_folders SET metadata_profile_id = NULL").execute(&db).await.unwrap();
        assert!(delete().await.profiles.iter().all(|p| p.id != id));
    }
}
