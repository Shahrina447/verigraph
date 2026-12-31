use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use notify::{
    Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{AccessKind, AccessMode},
};
use rusqlite::Connection;

const DEBOUNCE_WINDOW: Duration = Duration::from_millis(250);

fn is_watchable_file(path: &Path) -> bool {
    let s = path.to_string_lossy();
    if s.contains("/.git/")
        || s.contains("/__pycache__/")
        || s.contains("/.venv/")
        || s.contains("/venv/")
        || s.contains("/node_modules/")
        || s.contains("/target/")
    {
        return false;
    }
    let ext = path.extension().and_then(|e| e.to_str());
    if ext.is_some_and(lang::is_indexed_extension) {
        return true;
    }
    // Manifest/config files indexed into asset_refs also need re-index on save.
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(indexer::manifest::is_manifest)
}

/// Spawns a background file watcher that keeps the SQLite graph fresh.
/// Returns the watcher handle — keep it alive for the lifetime of `verigraph serve`.
pub fn spawn_watcher(
    repo_root: PathBuf,
    conn: Arc<Mutex<Connection>>,
) -> notify::Result<RecommendedWatcher> {
    let watch_root = std::fs::canonicalize(&repo_root).unwrap_or(repo_root);
    let (tx, rx) = mpsc::channel::<notify::Result<Event>>();

    let mut watcher = notify::recommended_watcher(tx)?;
    watcher.watch(&watch_root, RecursiveMode::Recursive)?;
    eprintln!("[verigraph-watcher] watching {}", watch_root.display());

    std::thread::Builder::new()
        .name("verigraph-watcher".into())
        .spawn(move || {
            let mut pending: HashSet<PathBuf> = HashSet::new();
            let mut last_event: Option<Instant> = None;

            loop {
                let timeout = match last_event {
                    Some(t) => DEBOUNCE_WINDOW.saturating_sub(t.elapsed()),
                    None => Duration::from_secs(3600),
                };

                match rx.recv_timeout(timeout) {
                    Ok(Ok(event)) => {
                        let relevant = matches!(
                            event.kind,
                            EventKind::Create(_)
                                | EventKind::Modify(_)
                                | EventKind::Remove(_)
                                | EventKind::Access(AccessKind::Close(AccessMode::Write))
                        );
                        if !relevant {
                            continue;
                        }
                        for path in event.paths {
                            if is_watchable_file(&path) {
                                pending.insert(path);
                                last_event = Some(Instant::now());
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        eprintln!("[verigraph-watcher] watch error: {err}");
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        last_event = None;
                        if pending.is_empty() {
                            continue;
                        }
                        let batch: Vec<PathBuf> = pending.drain().collect();

                        for abs_path in batch {
                            let rel_path = match abs_path.strip_prefix(&watch_root) {
                                Ok(r) => r.to_string_lossy().replace('\\', "/"),
                                Err(_) => continue,
                            };

                            match conn.lock() {
                                Ok(db) if abs_path.exists() => {
                                    match crate::reindex_single_file(&db, &watch_root, &rel_path) {
                                        Ok(true) => {
                                            eprintln!("[verigraph-watcher] reindexed {rel_path}");
                                        }
                                        Ok(false) => {
                                            eprintln!("[verigraph-watcher] unchanged {rel_path}");
                                        }
                                        Err(e) => {
                                            eprintln!(
                                                "[verigraph-watcher] failed to reindex {rel_path}: {e}"
                                            );
                                        }
                                    }
                                }
                                Ok(db) => {
                                    if let Err(e) =
                                        crate::remove_deleted_file_with_repo(&db, &rel_path, Some(&watch_root))
                                    {
                                        eprintln!(
                                            "[verigraph-watcher] failed to remove {rel_path}: {e}"
                                        );
                                    }
                                }
                                Err(error) => {
                                    eprintln!(
                                        "[verigraph-watcher] database lock poisoned while processing {rel_path}: {error}"
                                    );
                                }
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
        .expect("failed to spawn verigraph-watcher thread");

    Ok(watcher)
}
