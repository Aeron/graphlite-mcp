use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::Result;
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;

use crate::{db::GraphStore, indexer, parser};

/// Watches a project directory for source file changes and re-indexes them.
///
/// Keeps the notify watcher alive for the lifetime of the value. Drop to stop watching.
pub struct FileWatcher {
    // Keeping the notify watcher alive; dropped here stops all notifications
    _watcher: RecommendedWatcher,
    _task: tokio::task::JoinHandle<()>,
}

impl FileWatcher {
    /// Spawns a watcher on `root`, debouncing events and re-indexing changed files.
    pub fn spawn(root: PathBuf, store: Arc<GraphStore>) -> Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel::<Event>();

        // Creating the notify watcher; closure captures the tokio sender
        let mut watcher = RecommendedWatcher::new(
            move |res: notify::Result<Event>| {
                if let Ok(event) = res {
                    let _ = tx.send(event);
                }
            },
            Config::default(),
        )?;
        watcher.watch(&root, RecursiveMode::Recursive)?;

        let task = tokio::spawn(watch_loop(root, store, rx));

        Ok(FileWatcher {
            _watcher: watcher,
            _task: task,
        })
    }
}

/// Runs the debounce loop: collects events, flushes 500 ms after the last one.
async fn watch_loop(root: PathBuf, store: Arc<GraphStore>, mut rx: mpsc::UnboundedReceiver<Event>) {
    let debounce = Duration::from_millis(500);
    let mut pending: HashSet<PathBuf> = HashSet::new();
    let mut last_event = tokio::time::Instant::now();

    loop {
        tokio::select! {
            event = rx.recv() => {
                let Some(event) = event else { break };
                // Filtering to only create/modify events for supported extensions
                if matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)) {
                    for path in event.paths {
                        if parser::language_from_path(&path).is_some() {
                            pending.insert(path);
                        }
                    }
                    last_event = tokio::time::Instant::now();
                }
            }
            _ = tokio::time::sleep_until(last_event + debounce), if !pending.is_empty() => {
                let batch: Vec<PathBuf> = pending.drain().collect();
                process_batch(&root, &store, batch).await;
                last_event = tokio::time::Instant::now();
            }
        }
    }
    tracing::debug!("watch loop exited");
}

/// Re-indexes or removes each file in the batch.
async fn process_batch(root: &Path, store: &Arc<GraphStore>, paths: Vec<PathBuf>) {
    for path in paths {
        let Some(rel) = indexer::to_rel(&path, root) else {
            continue;
        };
        // Skipping events under ignored dirs (vendor, target, .git, etc.);
        // walkdir prunes these during the scan, but notify events do not.
        if indexer::is_ignored_rel(&rel) {
            continue;
        }
        let Some(lang) = parser::language_from_path(&path) else {
            continue;
        };

        if !path.exists() {
            // File removed: deleting its index entry
            if let Err(e) = store.delete_file(&rel).await {
                tracing::warn!(file = %rel, error = %e, "delete_file failed");
            } else {
                tracing::debug!(file = %rel, "removed from index");
            }
            continue;
        }

        let mtime = match indexer::file_mtime(&path) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(file = %rel, error = %e, "mtime read failed");
                continue;
            }
        };

        match indexer::index_one(&path, &rel, lang, mtime, store).await {
            Ok((nodes, edges)) => tracing::debug!(file = %rel, nodes, edges, "re-indexed"),
            Err(e) => tracing::warn!(file = %rel, error = %e, "re-index failed"),
        }
    }

    // Refreshing call-graph resolution after re-indexing changed files
    if let Err(e) = indexer::resolve_call_graph(root, store).await {
        tracing::warn!(error = %e, "call-graph re-resolution failed after file batch");
    }
}
