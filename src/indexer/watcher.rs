use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::Result;
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::{Mutex, mpsc};

use super::{ignore::IgnoreMatcher, project};
use crate::{
    db::{GraphStore, Language, LeaderGuard, ParseResult},
    embedding::EmbeddingService,
    parser,
};

/// Watches a project directory for source file changes and re-indexes them.
///
/// Keeps the notify watcher alive for the lifetime of the value. Drop to stop watching.
pub struct FileWatcher {
    // Keeping the notify watcher alive; dropped here stops all notifications
    _watcher: RecommendedWatcher,
}

impl FileWatcher {
    /// Spawns a watcher on `root`, debouncing events and re-indexing changed files.
    pub fn spawn(
        root: PathBuf,
        store: Arc<GraphStore>,
        leader: Arc<LeaderGuard>,
        maintenance: Arc<Mutex<()>>,
        embedding: Option<EmbeddingService>,
    ) -> Result<Self> {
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

        let ignores = Arc::new(IgnoreMatcher::new(&root));
        let _task = tokio::spawn(watch_loop(
            root,
            store,
            leader,
            maintenance,
            embedding,
            ignores,
            rx,
        ));

        Ok(FileWatcher { _watcher: watcher })
    }
}

/// Runs the debounce loop: collects events, flushes 500 ms after the last one.
///
/// Each flush re-indexes changed files in one transaction. Call-graph
/// re-resolution (a whole-project pass) is deferred until the event burst
/// fully settles, so a large drop (e.g. `go mod vendor`) resolves once rather
/// than after every intermediate batch.
async fn watch_loop(
    root: PathBuf,
    store: Arc<GraphStore>,
    _leader: Arc<LeaderGuard>,
    maintenance: Arc<Mutex<()>>,
    embedding: Option<EmbeddingService>,
    ignores: Arc<IgnoreMatcher>,
    mut rx: mpsc::UnboundedReceiver<Event>,
) {
    let debounce = Duration::from_millis(500);
    let mut pending: HashSet<PathBuf> = HashSet::new();
    let mut pending_removed_dirs: HashSet<PathBuf> = HashSet::new();
    let mut last_event = tokio::time::Instant::now();
    let mut resolve_dirty = false;

    loop {
        tokio::select! {
            event = rx.recv() => {
                let Some(event) = event else { break };
                // Filtering to only create/modify events for supported extensions
                if matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)) {
                    let is_remove = matches!(event.kind, EventKind::Remove(_));
                    for path in event.paths {
                        if parser::language_from_path(&path).is_some() {
                            pending.insert(path);
                        } else if is_remove {
                            // notify reports a removed directory as one event on
                            // the directory itself, not per contained file, so
                            // this can't be matched by the extension check above
                            pending_removed_dirs.insert(path);
                        }
                    }
                    last_event = tokio::time::Instant::now();
                }
            }
            _ = tokio::time::sleep_until(last_event + debounce), if !pending.is_empty() || !pending_removed_dirs.is_empty() || resolve_dirty => {
                let _maintenance = maintenance.lock().await;
                if !pending.is_empty() || !pending_removed_dirs.is_empty() {
                    // Flushing this batch; deferring resolution until events stop
                    let batch: Vec<PathBuf> = pending.drain().collect();
                    let removed_dirs: Vec<PathBuf> = pending_removed_dirs.drain().collect();
                    let mut changed = process_batch(&root, &store, &ignores, batch).await;
                    changed |= process_removed_dirs(&root, &store, &ignores, removed_dirs).await;
                    if changed {
                        resolve_dirty = true;
                    }
                    last_event = tokio::time::Instant::now();
                } else if resolve_dirty {
                    // Burst settled: refreshing derived indexes once
                    if let Err(e) = project::resolve_call_graph(&store).await {
                        tracing::warn!(error = %e, "call-graph re-resolution failed after file batch");
                    }
                    if let Some(embedding) = &embedding
                        && let Err(e) = project::refresh_embeddings(&store, embedding).await
                    {
                        tracing::warn!(error = %e, "semantic embedding refresh failed after file batch");
                    }
                    resolve_dirty = false;
                }
            }
        }
    }
    tracing::debug!("watch loop exited");
}

/// Applies a batch of changed paths: removals, then one indexing transaction.
///
/// Returns true when the graph changed, so the caller can schedule call-graph
/// re-resolution.
async fn process_batch(
    root: &Path,
    store: &Arc<GraphStore>,
    ignores: &IgnoreMatcher,
    paths: Vec<PathBuf>,
) -> bool {
    let mut jobs: Vec<(String, Language, i64, ParseResult)> = Vec::new();
    let mut changed = false;

    for path in paths {
        let Some(rel) = project::to_rel(&path, root) else {
            continue;
        };
        // Skipping events under ignore rules; the initial scan prunes these,
        // but notify events do not.
        if ignores.is_ignored(&path, false) {
            continue;
        }
        let Some(lang) = parser::language_from_path(&path) else {
            continue;
        };

        if !path.exists() {
            // File removed: deleting its index entry
            match store.delete_file(&rel).await {
                Ok(()) => {
                    tracing::debug!(file = %rel, "removed from index");
                    changed = true;
                }
                Err(e) => tracing::warn!(file = %rel, error = %e, "delete_file failed"),
            }
            continue;
        }

        let mtime = match project::file_mtime(&path) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(file = %rel, error = %e, "mtime read failed");
                continue;
            }
        };
        let source = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(file = %rel, error = %e, "read failed");
                continue;
            }
        };

        // Parsing off the DB path; the write itself happens once below
        let result = parser::parse_file(&source, &rel, lang);
        jobs.push((rel, lang, mtime, result));
    }

    if !jobs.is_empty() {
        let count = jobs.len();
        match store.index_files(jobs).await {
            Ok(()) => {
                tracing::debug!(files = count, "re-indexed batch");
                changed = true;
            }
            Err(e) => tracing::warn!(error = %e, "batch re-index failed"),
        }
    }

    changed
}

/// Sweeps stale rows for directories removed on disk.
///
/// notify collapses a directory removal into one event on the directory
/// path, so `process_batch`'s per-file removal check (which only matches
/// paths with a recognized source extension) never sees the contained
/// files. This deletes by path prefix instead.
async fn process_removed_dirs(
    root: &Path,
    store: &Arc<GraphStore>,
    ignores: &IgnoreMatcher,
    paths: Vec<PathBuf>,
) -> bool {
    let mut changed = false;
    for path in paths {
        if path.exists() || ignores.is_ignored(&path, true) {
            continue;
        }
        let Some(rel) = project::to_rel(&path, root) else {
            continue;
        };
        match store.delete_files_under_prefix(&rel).await {
            Ok(0) => {}
            Ok(removed) => {
                tracing::debug!(dir = %rel, removed, "removed stale index entries for deleted directory");
                changed = true;
            }
            Err(e) => tracing::warn!(dir = %rel, error = %e, "delete_files_under_prefix failed"),
        }
    }
    changed
}
