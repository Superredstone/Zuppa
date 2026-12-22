//! Watches the library folder and queues one library scan 30s after the last change, so files
//! dropped in by hand show up without a manual scan. Images written after a scan trigger one more scan,
//! which finds them in place, so it can't loop.
use notify::{Event, EventKind, RecursiveMode, Watcher};
use sqlx::PgPool;
use std::path::Path;
use std::time::Duration;

const QUIET: Duration = Duration::from_secs(30);

pub fn start(db: PgPool) {
    tokio::spawn(async move {
        loop {
            if let Err(e) = watch(&db).await {
                tracing::warn!("library watcher: {e:#}");
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        }
    });
}

/// Watches the current library path until it changes on the settings page (checked each minute).
async fn watch(db: &PgPool) -> anyhow::Result<()> {
    let root = crate::library::library_path(db).await?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut watcher = notify::recommended_watcher(move |e: notify::Result<Event>| {
        if let Ok(e) = e {
            let _ = tx.send(e);
        }
    })?;
    watcher.watch(Path::new(&root), RecursiveMode::Recursive)?;
    tracing::info!("watching {root} for changes");
    let mut dirty = false;
    loop {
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
                if crate::library::library_path(db).await? != root {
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
}
