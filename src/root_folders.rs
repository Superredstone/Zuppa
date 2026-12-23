//! Root folders: the music folders, and what artists added to each start with.
use askama::Template;
use axum::{
    Form, Router,
    extract::{Path, Query, State},
    response::Response,
    routing::{get, post},
};
use sqlx::PgPool;

use crate::{
    AppError, AppState,
    auth::User,
    custom::{answer, refuse},
    library::{self, MAIN_ROOT, MONITOR_OPTIONS},
    render, tags,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/settings/root-folders", get(page))
        .route("/settings/root-folders/suggest", get(suggest))
        .route("/settings/root-folders/{id}", get(edit).post(save))
        .route("/settings/root-folders/{id}/delete", post(delete))
}

/// A root folder as the dialogs need it: a profile it doesn't set is the default one.
#[derive(sqlx::FromRow)]
pub struct Root {
    pub id: i64,
    pub name: String,
    pub path: String,
    pub quality: i64,
    pub metadata: i64,
    pub monitor: String,
    pub monitor_new: bool,
}

/// All of them, the first one first.
pub async fn all(db: &PgPool) -> sqlx::Result<Vec<Root>> {
    sqlx::query_as(
        "SELECT id, name, path, coalesce(quality_profile_id, default_quality_profile(), 0) AS quality,
                coalesce(metadata_profile_id, default_metadata_profile()) AS metadata, monitor, monitor_new
         FROM root_folders ORDER BY id",
    )
    .fetch_all(db)
    .await
}

/// The one a new artist without files goes to.
pub async fn first(db: &PgPool) -> sqlx::Result<Root> {
    all(db).await?.into_iter().next().ok_or(sqlx::Error::RowNotFound)
}

#[derive(sqlx::FromRow)]
struct Row {
    id: i64,
    name: String,
    path: String,
    artists: i64,
    files: i64,
}

#[derive(Template)]
#[template(path = "settings_root_folders.html")]
struct Page {
    user: Option<User>,
    /// With whether the folder is there now.
    roots: Vec<(Row, bool)>,
    /// No download client yet: this page is the setup step before that one.
    setup: bool,
}

async fn page(user: User, State(s): State<AppState>) -> Result<Response, AppError> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, name, path, (SELECT count(*) FROM artists WHERE root_folder_id = d.id) AS artists, coalesce(f.files, 0) AS files
         FROM root_folders d LEFT JOIN (SELECT root_folder_of(path) AS root, count(*) AS files FROM files GROUP BY 1) f ON f.root = d.id ORDER BY id",
    )
    .fetch_all(&s.db)
    .await?;
    let roots = rows.into_iter().map(|r| {
        let there = std::path::Path::new(&r.path).is_dir();
        (r, there)
    });
    let setup = sqlx::query_scalar("SELECT NOT EXISTS (SELECT 1 FROM download_clients)").fetch_one(&s.db).await?;
    render(Page { user: Some(user), roots: roots.collect(), setup })
}

/// The add (id 0) or edit dialog.
#[derive(Template)]
#[template(path = "settings_root_folder.html")]
struct Dialog {
    id: i64,
    name: String,
    path: String,
    /// Why the path can't be edited; empty when it can.
    fixed: &'static str,
    /// None: the default profile.
    quality: Option<i64>,
    metadata: Option<i64>,
    monitor: String,
    monitor_new: bool,
    qualities: Vec<(i64, String)>,
    metadatas: Vec<(i64, String)>,
    tags: Vec<(i64, String, bool)>,
}

/// `LIBRARY_PATH` sets the first folder's path at every start, so a change here wouldn't last.
fn path_from_env() -> bool {
    std::env::var("LIBRARY_PATH").is_ok_and(|p| !p.trim().is_empty())
}

fn fixed(id: i64) -> &'static str {
    match id {
        0 => "",
        MAIN_ROOT if path_from_env() => "Set by LIBRARY_PATH.",
        MAIN_ROOT => "",
        _ => "To use another path, add it as a new root folder and give the artists that one.",
    }
}

async fn edit(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    type Saved = (String, String, Option<i64>, Option<i64>, String, bool);
    let saved: Option<Saved> =
        sqlx::query_as("SELECT name, path, quality_profile_id, metadata_profile_id, monitor, monitor_new FROM root_folders WHERE id = $1")
            .bind(id)
            .fetch_optional(&s.db)
            .await?;
    let (name, path, quality, metadata, monitor, monitor_new) = saved.unwrap_or_else(|| (String::new(), String::new(), None, None, "all".into(), true));
    let ticked: Vec<i64> = sqlx::query_scalar("SELECT tag_id FROM root_folder_tags WHERE root_folder_id = $1").bind(id).fetch_all(&s.db).await?;
    let profiles = crate::profiles::Choices::load(&s.db).await?;
    render(Dialog {
        id,
        name,
        path,
        fixed: fixed(id),
        quality,
        metadata,
        monitor,
        monitor_new,
        qualities: profiles.quality,
        metadatas: profiles.metadata,
        tags: tags::choices(&s.db, &ticked).await?,
    })
}

#[derive(serde::Deserialize)]
struct Typed {
    path: String,
}

#[derive(Template)]
#[template(path = "folder_suggestions.html")]
struct Suggestions {
    folders: Vec<String>,
}

async fn suggest(_: User, Query(typed): Query<Typed>) -> Result<Response, AppError> {
    render(Suggestions { folders: matching_folders(typed.path.trim()) })
}

/// The first 100 folders whose path starts with what was typed, ignoring letter case in the last part. Hidden ones
/// only show once their dot is typed; a folder that can't be read has none.
fn matching_folders(typed: &str) -> Vec<String> {
    let Some((parent, start)) = (if typed.is_empty() { "/" } else { typed }).rsplit_once('/') else { return Vec::new() };
    if !parent.is_empty() && !parent.starts_with('/') {
        return Vec::new();
    }
    let start = start.to_lowercase();
    let Ok(entries) = std::fs::read_dir(format!("{parent}/")) else { return Vec::new() };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.to_lowercase().starts_with(&start) && (start.starts_with('.') || !n.starts_with('.')))
        .collect();
    names.sort_by_key(|n| n.to_lowercase());
    names.into_iter().map(|n| format!("{parent}/{n}")).filter(|p| std::path::Path::new(p).is_dir()).take(100).collect()
}

async fn save(_: User, State(s): State<AppState>, Path(id): Path<i64>, Form(form): Form<Vec<(String, String)>>) -> Result<Response, AppError> {
    answer(store(&s.db, id, &form).await.map(|_| "/settings/root-folders".into()))
}

/// Adds (id 0) or changes a root folder; returns its id.
pub(crate) async fn store(db: &PgPool, id: i64, form: &[(String, String)]) -> anyhow::Result<i64> {
    let field = |name: &str| form.iter().find(|(n, _)| n == name).map(|(_, v)| v.trim()).unwrap_or_default();
    let name = field("name");
    if name.is_empty() {
        return refuse("Enter a name.");
    }
    let monitor = field("monitor");
    if !MONITOR_OPTIONS.contains(&monitor) {
        return refuse("Choose what to monitor.");
    }
    let old: Option<String> = sqlx::query_scalar("SELECT path FROM root_folders WHERE id = $1").bind(id).fetch_optional(db).await?;
    if old.is_none() && id != 0 {
        return refuse("This root folder is gone. Reload the page.");
    }
    let path = match field("path") {
        // Left out where it can't be edited.
        _ if !fixed(id).is_empty() => old.clone().unwrap_or_default(),
        "/" => "/".into(),
        p => p.trim_end_matches('/').to_owned(),
    };
    let moved = old.as_ref() != Some(&path);
    if moved {
        check_path(db, id, &path).await?;
    }
    let mut tx = db.begin().await?;
    let sql = if id == 0 {
        "INSERT INTO root_folders (name, path, quality_profile_id, metadata_profile_id, monitor, monitor_new)
         VALUES ($1, $2, $3, $4, $5, $6) RETURNING id"
    } else {
        "UPDATE root_folders SET name = $1, path = $2, quality_profile_id = $3, metadata_profile_id = $4, monitor = $5, monitor_new = $6
         WHERE id = $7 RETURNING id"
    };
    let mut query = sqlx::query_scalar(sql)
        .bind(name)
        .bind(&path)
        .bind(field("quality_profile").parse::<i64>().ok())
        .bind(field("metadata_profile").parse::<i64>().ok())
        .bind(monitor)
        .bind(!field("monitor_new").is_empty());
    if id != 0 {
        query = query.bind(id);
    }
    let id: i64 = query.fetch_one(&mut *tx).await?;
    let ids = tags::from_form(&mut tx, form).await?;
    tags::set(&mut tx, tags::On::RootFolder, id, &ids).await?;
    tx.commit().await?;
    if moved {
        crate::jobs::enqueue_once(db, "library_scan", serde_json::Value::Null).await?;
    }
    Ok(id)
}

/// Refuses a path Zuppa can't use as root folder `id`.
async fn check_path(db: &PgPool, id: i64, path: &str) -> anyhow::Result<()> {
    if !path.starts_with('/') {
        return refuse("Enter the full path, starting with /.");
    }
    if !std::path::Path::new(path).is_dir() {
        return refuse("Zuppa sees no folder at this path. In Docker, it must be mounted in Zuppa's container.");
    }
    if library::overlaps(db, id, path).await? {
        return refuse(library::OVERLAPS);
    }
    // Permissions, read-only mounts and the like: only trying tells.
    let probe = std::path::Path::new(path).join(format!(".zuppa-{}", uuid::Uuid::new_v4()));
    let tried = std::fs::File::create_new(&probe).and_then(|_| std::fs::remove_file(&probe)).and_then(|()| std::fs::read_dir(path));
    if let Err(e) = tried {
        tracing::warn!("root folder {path}: {e}");
        return refuse("Zuppa can't read and write in this folder. Check its permissions.");
    }
    Ok(())
}

async fn delete(_: User, State(s): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    answer(remove(&s.db, id).await.map(|()| "/settings/root-folders".into()))
}

/// Forgets a root folder and what is known of its files; the music stays on disk.
pub(crate) async fn remove(db: &PgPool, id: i64) -> anyhow::Result<()> {
    if id == MAIN_ROOT {
        return refuse("The first root folder can't be removed.");
    }
    let mut tx = db.begin().await?;
    // Locked, so that no artist gets it meanwhile.
    let Some(path) = sqlx::query_scalar::<_, String>("SELECT path FROM root_folders WHERE id = $1 FOR UPDATE").bind(id).fetch_optional(&mut *tx).await? else {
        return Ok(());
    };
    let (artists, upgrades): (bool, bool) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM artists WHERE root_folder_id = $1),
                EXISTS (SELECT 1 FROM downloads WHERE state = 'upgrade' AND root_folder_of(staged[1]) = $1)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if artists {
        return refuse("Artists still use this root folder. Give them another one first.");
    }
    if upgrades {
        return refuse("An upgrade in this folder waits for you on the Downloads page. Replace or discard it first.");
    }
    sqlx::query("DELETE FROM files WHERE root_folder_of(path) = $1").bind(id).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM root_folders WHERE id = $1").bind(id).execute(&mut *tx).await?;
    tx.commit().await?;
    tracing::info!("removed root folder {path}; its files stay on disk");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(fields: &[(&str, &str)]) -> Vec<(String, String)> {
        fields.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect()
    }

    fn why<T: std::fmt::Debug>(r: anyhow::Result<T>) -> String {
        r.unwrap_err().downcast::<crate::custom::Refused>().unwrap().to_string()
    }

    #[test]
    fn suggests_folders() {
        let dir = std::env::temp_dir().join(format!("zuppa-root-suggest-{}", std::process::id()));
        for name in ["Music/Rock", "movies", ".hidden"] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
        }
        std::fs::write(dir.join("mu.txt"), "").unwrap();
        let d = dir.to_str().unwrap();
        let found = |typed: &str| matching_folders(&format!("{d}{typed}")).iter().map(|p| p[d.len()..].to_owned()).collect::<Vec<_>>();
        assert_eq!(found("/"), ["/movies", "/Music"]);
        assert_eq!(found("/mu"), ["/Music"]);
        assert_eq!(found("/Music/"), ["/Music/Rock"]);
        assert_eq!(found("/.h"), ["/.hidden"]);
        assert!(found("/missing/").is_empty());
        assert!(matching_folders("src").is_empty() && matching_folders("src/").is_empty());
        assert!(!matching_folders("").is_empty() && matching_folders("") == matching_folders("/"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn adding_editing_and_removing(db: PgPool) {
        let dir = std::env::temp_dir().join(format!("zuppa-root-form-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        std::os::unix::fs::symlink(dir.join("a"), dir.join("link")).unwrap();
        let p = |name: &str| dir.join(name).to_str().unwrap().to_owned();
        let add = async |path: &str| store(&db, 0, &form(&[("name", "Two"), ("path", path), ("monitor", "none"), ("new_tags", "rock")])).await;
        assert!(why(add("relative").await).contains("full path"));
        assert!(why(add(&p("missing")).await).contains("no folder"));
        add(&format!("{}/", p("a"))).await.unwrap();
        for path in [p("a"), p("a/b"), p("link"), dir.to_str().unwrap().to_owned()] {
            assert_eq!(why(add(&path).await), library::OVERLAPS, "{path}");
        }
        assert_eq!(std::fs::read_dir(dir.join("a")).unwrap().count(), 1, "the write test leaves nothing");
        let roots = all(&db).await.unwrap();
        let (id, path) = (roots[1].id, roots[1].path.clone());
        assert_eq!((roots.len(), path, roots[1].monitor.as_str(), roots[1].monitor_new), (2, p("a"), "none", false));
        let scans: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE kind = 'library_scan'").fetch_one(&db).await.unwrap();
        assert_eq!(scans, 1);

        // The path stays; everything else changes.
        store(&db, id, &form(&[("name", "Three"), ("path", "/elsewhere"), ("monitor", "all"), ("monitor_new", "true"), ("quality_profile", "2")]))
            .await
            .unwrap();
        let r = all(&db).await.unwrap().remove(1);
        assert_eq!((r.name.as_str(), r.path, r.quality, r.monitor_new), ("Three", p("a"), 2, true));
        let tags: i64 = sqlx::query_scalar("SELECT count(*) FROM root_folder_tags").fetch_one(&db).await.unwrap();
        assert_eq!(tags, 0);

        sqlx::query("INSERT INTO artists (mbid, name, sort_name, root_folder_id) VALUES (gen_random_uuid(), 'A', 'A', $1)")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        for path in [p("a/x.mp3"), p("a b.mp3")] {
            sqlx::query("INSERT INTO files (path, size, format) VALUES ($1, 1, 'mp3')").bind(path).execute(&db).await.unwrap();
        }
        assert!(why(remove(&db, id).await).contains("Artists"));
        assert!(why(remove(&db, MAIN_ROOT).await).contains("first"));
        sqlx::query("UPDATE artists SET root_folder_id = 1").execute(&db).await.unwrap();
        remove(&db, id).await.unwrap();
        let left: Vec<String> = sqlx::query_scalar("SELECT path FROM files").fetch_all(&db).await.unwrap();
        assert_eq!((left, all(&db).await.unwrap().len(), dir.join("a").is_dir()), (vec![p("a b.mp3")], 1, true));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
