//! Watches the root folders and queues one library scan 30s after the last change, so files
//! dropped in by hand show up without a manual scan. Images written after a scan trigger one more scan,
//! which finds them in place, so it can't loop.
use notify::{Event, EventKind, RecursiveMode, Watcher};
use sqlx::PgPool;
use std::path::Path;
use std::time::{Duration, Instant};

const QUIET: Duration = Duration::from_secs(30);
/// Not each minute: a try walks the folder up to the part that fails.
const RETRY: Duration = Duration::from_secs(300);

pub fn start(db: PgPool) {
    tokio::spawn(async move {
        let mut missing = Vec::new();
        loop {
            if let Err(e) = watch(&db, &mut missing).await {
                tracing::warn!("library watcher: {e:#}");
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        }
    });
}

/// The root folders that are there now; one on an unmounted drive must not stop the watch on the others.
async fn present(db: &PgPool) -> anyhow::Result<Vec<String>> {
    let mut roots = crate::library::mounted_roots(db).await?;
    roots.retain(|r| Path::new(r).is_dir());
    Ok(roots)
}

/// Starts watching the `pending` folders and keeps those that fail in it; true if any is watched now.
/// Trying a folder again is safe: notify updates the watches a failed try left behind.
fn add(watcher: &mut impl Watcher, pending: &mut Vec<String>, warn: bool) -> bool {
    let before = pending.len();
    pending.retain(|root| match watcher.watch(Path::new(root), RecursiveMode::Recursive) {
        Ok(()) => {
            tracing::info!("watching {root} for changes");
            false
        }
        Err(e) => {
            if warn {
                tracing::warn!("library watcher: {root}: {e}; will try again");
            }
            true
        }
    });
    pending.len() < before
}

/// Watches the root folders until one is added, changed, or comes or goes (checked each minute).
/// `missing` carries the folders not watched to the next call, which queues a scan if one is back.
async fn watch(db: &PgPool, missing: &mut Vec<String>) -> anyhow::Result<()> {
    let all = crate::library::root_paths(db).await?;
    let roots = present(db).await?;
    let back = roots.iter().any(|r| missing.contains(r));
    // All of them until the watch is on, as an error below leaves none watched.
    *missing = all;
    anyhow::ensure!(!roots.is_empty(), "no root folder can be read");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut watcher = notify::recommended_watcher(move |e: notify::Result<Event>| {
        if let Ok(e) = e {
            let _ = tx.send(e);
        }
    })?;
    let mut failed = roots.clone();
    anyhow::ensure!(add(&mut watcher, &mut failed, true), "no root folder can be watched");
    if back {
        tracing::info!("a root folder is back, queueing a scan");
        crate::jobs::enqueue_once(db, "library_scan", serde_json::Value::Null).await?;
    }
    missing.retain(|r| !roots.contains(r));
    let mut tried = Instant::now();
    let mut dirty = false;
    loop {
        // Here and not when idle, as a busy folder could put that off forever.
        if !failed.is_empty() && tried.elapsed() >= RETRY {
            // What changed while a folder was not watched needs a scan too.
            dirty |= add(&mut watcher, &mut failed, false);
            tried = Instant::now();
        }
        let wait = if dirty { QUIET } else { Duration::from_secs(60) };
        match tokio::time::timeout(wait, rx.recv()).await {
            Ok(Some(e)) => dirty |= relevant(&e),
            Ok(None) => anyhow::bail!("watcher stopped"),
            Err(_) if dirty => {
                dirty = false;
                tracing::info!("library changed on disk, queueing a scan");
                crate::jobs::enqueue_once(db, "library_scan", serde_json::Value::Null).await?;
            }
            Err(_) => {
                if present(db).await? != roots {
                    return Ok(());
                }
            }
        }
    }
}

/// A create, rename or delete outside the staged-upgrades folder.
fn relevant(e: &Event) -> bool {
    matches!(e.kind, EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(notify::event::ModifyKind::Name(_)))
        && e.paths.iter().any(|p| !p.components().any(|c| c.as_os_str() == crate::library::UPGRADES_DIR))
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{AccessKind, CreateKind, ModifyKind};

    fn ev(kind: EventKind, path: &str) -> Event {
        Event::new(kind).add_path(path.into())
    }

    #[test]
    fn relevant_events() {
        assert!(relevant(&ev(EventKind::Create(CreateKind::File), "/m/A/x.flac")));
        assert!(relevant(&ev(EventKind::Modify(ModifyKind::Name(notify::event::RenameMode::Any)), "/m/A")));
        assert!(!relevant(&ev(EventKind::Access(AccessKind::Any), "/m/A/x.flac")));
        assert!(!relevant(&ev(EventKind::Modify(ModifyKind::Any), "/m/A/x.flac")));
        assert!(!relevant(&ev(EventKind::Create(CreateKind::File), "/m/.zuppa-upgrades/3/x.flac")));
    }

    #[test]
    fn failed_folder_is_watched_later() {
        let dir = std::env::temp_dir().join(format!("zuppa-watch-{}", std::process::id()));
        let (good, bad) = (dir.join("good"), dir.join("bad"));
        std::fs::create_dir_all(&good).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher = notify::recommended_watcher(tx).unwrap();
        let mut failed = vec![good.display().to_string(), bad.display().to_string()];
        assert!(add(&mut watcher, &mut failed, true));
        assert_eq!(failed, [bad.display().to_string()]);
        assert!(!add(&mut watcher, &mut failed, false));

        std::fs::create_dir(&bad).unwrap();
        assert!(add(&mut watcher, &mut failed, false));
        assert!(failed.is_empty());
        for song in [good.join("x.flac"), bad.join("x.flac")] {
            std::fs::write(&song, "").unwrap();
            while !rx.recv_timeout(Duration::from_secs(5)).unwrap().is_ok_and(|e| relevant(&e) && e.paths.contains(&song)) {}
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn returning_folder_is_scanned(db: PgPool) {
        let dir = std::env::temp_dir().join(format!("zuppa-watch-back-{}", std::process::id()));
        let (a, b) = (dir.join("a"), dir.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        sqlx::query("DELETE FROM root_folders").execute(&db).await.unwrap();
        for path in [&a, &b] {
            sqlx::query("INSERT INTO root_folders (name, path) VALUES ('Test', $1)").bind(path.to_str()).execute(&db).await.unwrap();
        }
        let mut missing = Vec::new();
        // Watches for a second; returns how many scans that queued.
        let mut scans = async || {
            let _ = tokio::time::timeout(Duration::from_secs(1), watch(&db, &mut missing)).await;
            sqlx::query("DELETE FROM jobs WHERE kind = 'library_scan'").execute(&db).await.unwrap().rows_affected()
        };
        assert_eq!(scans().await, 0, "one is missing from the start");
        std::fs::create_dir(&b).unwrap();
        assert_eq!(scans().await, 1, "it is back");
        assert_eq!(scans().await, 0, "nothing changed");
        std::fs::remove_dir(&b).unwrap();
        assert_eq!(scans().await, 0, "it is gone");
        std::fs::remove_dir(&a).unwrap();
        assert_eq!(scans().await, 0, "all are gone");
        std::fs::create_dir(&a).unwrap();
        assert_eq!(scans().await, 1, "one is back after an error");
        let song = a.join("x.mp3");
        sqlx::query("INSERT INTO files (path, size, format) VALUES ($1, 1, 'mp3')").bind(song.to_str()).execute(&db).await.unwrap();
        assert_eq!(scans().await, 0, "only its empty mount point is left");
        std::fs::write(&song, "").unwrap();
        assert_eq!(scans().await, 1, "it is mounted again");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
