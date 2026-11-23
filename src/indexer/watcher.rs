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
    let mut pending_ignore_change = false;
    let mut last_event = tokio::time::Instant::now();
    let mut resolve_dirty = false;

    loop {
        tokio::select! {
            event = rx.recv() => {
                let Some(event) = event else { break };
                // Collecting source and ignore changes for the next maintenance batch
                if matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)) {
                    let is_remove = matches!(event.kind, EventKind::Remove(_));
                    for path in event.paths {
                        if path.starts_with(&root) && path.file_name().is_some_and(|name| name == ".gitignore") {
                            pending_ignore_change = true;
                        } else if parser::language_from_path(&path).is_some() {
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
            _ = tokio::time::sleep_until(last_event + debounce), if pending_ignore_change || !pending.is_empty() || !pending_removed_dirs.is_empty() || resolve_dirty => {
                let _maintenance = maintenance.lock().await;
                if pending_ignore_change || !pending.is_empty() || !pending_removed_dirs.is_empty() {
                    // Refreshing rules in case startup or explicit scans changed them
                    ignores.clear();
                    // Scanning the project after ignore changes to reconcile unseen files and stale rows
                    let changed = if pending_ignore_change {
                        pending_ignore_change = false;
                        pending.clear();
                        pending_removed_dirs.clear();
                        match project::scan_project(&root, &root, &store).await {
                            Ok(changed) => changed,
                            Err(e) => {
                                tracing::warn!(error = %e, "project scan failed after gitignore change");
                                false
                            }
                        }
                    } else {
                        let batch: Vec<PathBuf> = pending.drain().collect();
                        let removed_dirs: Vec<PathBuf> = pending_removed_dirs.drain().collect();
                        let mut changed = process_batch(&root, &store, &ignores, batch).await;
                        changed |= process_removed_dirs(&root, &store, &ignores, removed_dirs).await;
                        changed
                    };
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
                        tracing::warn!(error = %format_args!("{e:#}"), "semantic embedding refresh failed after file batch");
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
    ignores: &Arc<IgnoreMatcher>,
    paths: Vec<PathBuf>,
) -> bool {
    let root = root.to_path_buf();
    let ignores = Arc::clone(ignores);
    let prepared = tokio::task::spawn_blocking(move || {
        let mut jobs: Vec<(String, Language, i64, ParseResult)> = Vec::new();
        let mut removed = Vec::new();
        for path in paths {
            let Some(rel) = project::to_rel(&path, &root) else {
                continue;
            };
            let Some(lang) = parser::language_from_path(&path) else {
                continue;
            };
            let exists = match path.try_exists() {
                Ok(exists) => exists,
                Err(error) => {
                    tracing::warn!(file = %rel, %error, "existence check failed; skipping watcher path and retaining index entries");
                    continue;
                }
            };
            // Skipping ignored events while scans reconcile changed ignore rules
            if ignores.is_ignored(&path, false) {
                continue;
            }
            if !exists {
                removed.push(rel);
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

            // Preparing parsed files before the indexing transaction
            let result = parser::parse_file(&source, &rel, lang);
            jobs.push((rel, lang, mtime, result));
        }
        (jobs, removed)
    })
    .await;
    let (jobs, removed) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            tracing::warn!(%error, "watcher batch preparation task failed; retaining index entries");
            return false;
        }
    };

    // Applying confirmed removals outside the blocking preparation task
    let mut changed = false;
    for rel in removed {
        match store.delete_file(&rel).await {
            Ok(()) => {
                tracing::debug!(file = %rel, "removed from index");
                changed = true;
            }
            Err(e) => tracing::warn!(file = %rel, error = %e, "delete_file failed"),
        }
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
    ignores: &Arc<IgnoreMatcher>,
    paths: Vec<PathBuf>,
) -> bool {
    let root = root.to_path_buf();
    let ignores = Arc::clone(ignores);
    let prepared = tokio::task::spawn_blocking(move || {
        let mut removed = Vec::new();
        for path in paths {
            let Some(rel) = project::to_rel(&path, &root) else {
                continue;
            };
            match path.try_exists() {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(dir = %rel, %error, "existence check failed; skipping watcher directory and retaining index entries");
                    continue;
                }
            }
            if !ignores.is_ignored(&path, true) {
                removed.push(rel);
            }
        }
        removed
    })
    .await;
    let removed = match prepared {
        Ok(removed) => removed,
        Err(error) => {
            tracing::warn!(%error, "watcher directory preparation task failed; retaining index entries");
            return false;
        }
    };

    // Removing confirmed directory prefixes outside the blocking preparation task
    let mut changed = false;
    for rel in removed {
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

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, path::Path, sync::Arc, time::Duration};

    use notify::{
        Event, EventKind,
        event::{CreateKind, ModifyKind, RemoveKind},
    };
    use tokio::sync::{Mutex, mpsc};

    use super::{FileWatcher, IgnoreMatcher, process_batch, process_removed_dirs, watch_loop};
    use crate::{
        db::{GraphStore, LeaderGuard},
        indexer::project,
    };

    fn send_event(tx: &mpsc::UnboundedSender<Event>, kind: EventKind, path: &Path) {
        tx.send(Event::new(kind).add_path(path.to_path_buf()))
            .unwrap();
    }

    async fn wait_for_files(store: &Arc<GraphStore>, expected: &[&str]) {
        let expected: HashSet<_> = expected.iter().map(|path| path.to_string()).collect();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let files: HashSet<_> = store
                    .indexed_file_mtimes()
                    .await
                    .unwrap()
                    .into_keys()
                    .collect();
                if files == expected {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("watcher did not reconcile indexed files");
    }

    async fn start_watcher(
        root: &Path,
        db_path: &Path,
    ) -> (
        Arc<GraphStore>,
        Arc<IgnoreMatcher>,
        mpsc::UnboundedSender<Event>,
    ) {
        let store = Arc::new(GraphStore::open(db_path, "test-model", 2).await.unwrap());
        let leader = Arc::new(LeaderGuard::try_acquire(db_path).unwrap().unwrap());
        let ignores = Arc::new(IgnoreMatcher::new(root));
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(watch_loop(
            root.to_path_buf(),
            Arc::clone(&store),
            leader,
            Arc::new(Mutex::new(())),
            None,
            Arc::clone(&ignores),
            rx,
        ));
        (store, ignores, tx)
    }

    #[tokio::test]
    async fn native_watcher_indexes_create_rename_and_remove() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let db_path = dir.path().join("graph.db");
        let store = Arc::new(GraphStore::open(&db_path, "test-model", 2).await.unwrap());
        let leader = Arc::new(LeaderGuard::try_acquire(&db_path).unwrap().unwrap());
        let _watcher = FileWatcher::spawn(
            root.clone(),
            Arc::clone(&store),
            leader,
            Arc::new(Mutex::new(())),
            None,
        )
        .unwrap();

        // Exercising the native backend rather than injecting synthetic events
        let source = root.join("source.rs");
        std::fs::write(&source, "fn source() {}\n").unwrap();
        wait_for_files(&store, &["source.rs"]).await;
        assert_eq!(store.file_symbols("source.rs").await.unwrap().len(), 1);

        let renamed = root.join("renamed.rs");
        std::fs::rename(&source, &renamed).unwrap();
        wait_for_files(&store, &["renamed.rs"]).await;

        std::fs::remove_file(&renamed).unwrap();
        wait_for_files(&store, &[]).await;
    }

    #[tokio::test]
    async fn missing_files_and_directories_remove_index_entries() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("project");
        let removed_dir = root.join("nested");
        let source = root.join("source.rs");
        std::fs::create_dir_all(&removed_dir).unwrap();
        std::fs::write(&source, "fn source() {}\n").unwrap();
        std::fs::write(removed_dir.join("nested.rs"), "fn nested() {}\n").unwrap();
        let store = Arc::new(
            GraphStore::open(&dir.path().join("graph.db"), "test-model", 2)
                .await
                .unwrap(),
        );
        let ignores = Arc::new(IgnoreMatcher::new(&root));
        assert!(project::scan_project(&root, &root, &store).await.unwrap());

        std::fs::remove_file(&source).unwrap();
        std::fs::remove_dir_all(&removed_dir).unwrap();
        assert!(process_batch(&root, &store, &ignores, vec![source]).await);
        assert!(process_removed_dirs(&root, &store, &ignores, vec![removed_dir]).await);
        assert!(store.indexed_file_mtimes().await.unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn filesystem_errors_retain_file_and_directory_index_entries() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("project");
        let removed_dir = root.join("nested");
        let source = root.join("source.rs");
        std::fs::create_dir_all(&removed_dir).unwrap();
        std::fs::write(&source, "fn source() {}\n").unwrap();
        std::fs::write(removed_dir.join("nested.rs"), "fn nested() {}\n").unwrap();
        let store = Arc::new(
            GraphStore::open(&dir.path().join("graph.db"), "test-model", 2)
                .await
                .unwrap(),
        );
        let ignores = Arc::new(IgnoreMatcher::new(&root));
        assert!(project::scan_project(&root, &root, &store).await.unwrap());
        let indexed = store.indexed_file_mtimes().await.unwrap();

        // Triggering filesystem errors with local symlink loops instead of permission changes
        std::fs::remove_file(&source).unwrap();
        symlink("source.rs", &source).unwrap();
        std::fs::remove_dir_all(&removed_dir).unwrap();
        symlink("nested", &removed_dir).unwrap();
        assert!(source.try_exists().is_err());
        assert!(removed_dir.try_exists().is_err());
        assert!(!process_batch(&root, &store, &ignores, vec![source]).await);
        assert!(!process_removed_dirs(&root, &store, &ignores, vec![removed_dir]).await);
        assert_eq!(store.indexed_file_mtimes().await.unwrap(), indexed);
    }

    #[tokio::test]
    async fn root_gitignore_modify_delete_create_reconciles_index() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("project");
        let db_path = dir.path().join("graph.db");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("generated")).unwrap();
        std::fs::write(root.join("src/keep.rs"), "fn keep() {}\n").unwrap();
        std::fs::write(root.join("src/hidden.rs"), "fn hidden() {}\n").unwrap();
        let deleted = root.join("src/deleted.rs");
        std::fs::write(&deleted, "fn deleted() {}\n").unwrap();
        std::fs::write(root.join("generated/gen.rs"), "fn gen() {}\n").unwrap();
        let gitignore = root.join(".gitignore");
        std::fs::write(&gitignore, "generated/\n").unwrap();

        let (store, ignores, tx) = start_watcher(&root, &db_path).await;
        assert!(ignores.is_ignored(&root.join("generated/gen.rs"), false));
        project::scan_project(&root, &root, &store).await.unwrap();
        wait_for_files(&store, &["src/keep.rs", "src/hidden.rs", "src/deleted.rs"]).await;

        std::fs::remove_file(deleted).unwrap();
        std::fs::write(&gitignore, "src/hidden.rs\n").unwrap();
        send_event(&tx, EventKind::Modify(ModifyKind::Any), &gitignore);
        wait_for_files(&store, &["src/keep.rs", "generated/gen.rs"]).await;
        assert!(!ignores.is_ignored(&root.join("generated/gen.rs"), false));

        std::fs::remove_file(&gitignore).unwrap();
        send_event(&tx, EventKind::Remove(RemoveKind::File), &gitignore);
        wait_for_files(
            &store,
            &["src/keep.rs", "src/hidden.rs", "generated/gen.rs"],
        )
        .await;

        std::fs::write(&gitignore, "generated/\n").unwrap();
        send_event(&tx, EventKind::Create(CreateKind::File), &gitignore);
        wait_for_files(&store, &["src/keep.rs", "src/hidden.rs"]).await;
    }

    #[tokio::test]
    async fn nested_gitignore_create_modify_delete_reconciles_index() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("project");
        let db_path = dir.path().join("graph.db");
        std::fs::create_dir_all(root.join("src/gen")).unwrap();
        std::fs::write(root.join("src/gen/old.rs"), "fn old() {}\n").unwrap();
        std::fs::write(root.join("src/keep.rs"), "fn keep() {}\n").unwrap();
        let gitignore = root.join("src/.gitignore");

        let (store, ignores, tx) = start_watcher(&root, &db_path).await;
        assert!(!ignores.is_ignored(&root.join("src/gen/old.rs"), false));
        project::scan_project(&root, &root, &store).await.unwrap();
        wait_for_files(&store, &["src/gen/old.rs", "src/keep.rs"]).await;

        std::fs::write(&gitignore, "gen/\n").unwrap();
        send_event(&tx, EventKind::Create(CreateKind::File), &gitignore);
        wait_for_files(&store, &["src/keep.rs"]).await;

        std::fs::write(&gitignore, "keep.rs\n").unwrap();
        send_event(&tx, EventKind::Modify(ModifyKind::Any), &gitignore);
        wait_for_files(&store, &["src/gen/old.rs"]).await;

        std::fs::remove_file(&gitignore).unwrap();
        send_event(&tx, EventKind::Remove(RemoveKind::File), &gitignore);
        wait_for_files(&store, &["src/gen/old.rs", "src/keep.rs"]).await;
    }

    #[tokio::test]
    async fn source_batch_refreshes_rules_after_explicit_scan() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("project");
        let db_path = dir.path().join("graph.db");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let hidden = root.join("src/hidden.rs");
        let visible = root.join("src/visible.rs");
        std::fs::write(&hidden, "fn hidden() {}\n").unwrap();

        let (store, ignores, tx) = start_watcher(&root, &db_path).await;
        assert!(!ignores.is_ignored(&hidden, false));
        project::scan_project(&root, &root, &store).await.unwrap();
        std::fs::write(root.join(".gitignore"), "src/hidden.rs\n").unwrap();
        project::scan_project(&root, &root, &store).await.unwrap();
        assert!(store.indexed_file_mtimes().await.unwrap().is_empty());

        std::fs::write(&hidden, "fn changed() {}\n").unwrap();
        std::fs::write(&visible, "fn visible() {}\n").unwrap();
        send_event(&tx, EventKind::Modify(ModifyKind::Any), &hidden);
        send_event(&tx, EventKind::Create(CreateKind::File), &visible);
        wait_for_files(&store, &["src/visible.rs"]).await;
        assert!(ignores.is_ignored(&hidden, false));
    }
}
