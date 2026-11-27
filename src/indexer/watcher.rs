use std::{
    collections::HashSet,
    path::{Component, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::Result;
use notify::{
    Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{CreateKind, ModifyKind, RemoveKind},
};
use tokio::{
    sync::{Mutex, mpsc},
    time::Instant,
};

use super::project;
use crate::{
    db::{GraphStore, LeaderGuard},
    embedding::EmbeddingService,
    parser,
};

const DEBOUNCE: Duration = Duration::from_millis(500);
const RETRY_DELAY: Duration = Duration::from_secs(5);

/// Watches a project directory until dropped.
pub struct FileWatcher {
    _watcher: RecommendedWatcher,
}

impl FileWatcher {
    /// Spawns a watcher that reconciles the index after each burst of events.
    pub fn spawn(
        root: PathBuf,
        store: Arc<GraphStore>,
        leader: Arc<LeaderGuard>,
        maintenance: Arc<Mutex<()>>,
        embedding: Option<EmbeddingService>,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut watcher = RecommendedWatcher::new(
            move |event| {
                let _ = tx.send(event);
            },
            Config::default(),
        )?;
        watcher.watch(&root, RecursiveMode::Recursive)?;
        tokio::spawn(watch_loop(root, store, leader, maintenance, embedding, rx));
        Ok(Self { _watcher: watcher })
    }
}

async fn watch_loop(
    root: PathBuf,
    store: Arc<GraphStore>,
    _leader: Arc<LeaderGuard>,
    maintenance: Arc<Mutex<()>>,
    embedding: Option<EmbeddingService>,
    mut rx: mpsc::UnboundedReceiver<notify::Result<Event>>,
) {
    let mut paths = HashSet::new();
    let mut reconcile_all = false;
    let mut retry_calls = false;
    let mut deadline = Instant::now();
    loop {
        tokio::select! {
            event = rx.recv() => {
                let Some(event) = event else { break };
                let event = match event {
                    Ok(event) => event,
                    Err(error) => {
                        tracing::warn!(%error, "watcher backend error; scheduling a project rescan");
                        paths.insert(PathBuf::new());
                        deadline = Instant::now() + DEBOUNCE;
                        continue;
                    }
                };
                if event.need_rescan() || matches!(event.kind, EventKind::Any | EventKind::Other) {
                    paths.insert(PathBuf::new());
                    deadline = Instant::now() + DEBOUNCE;
                    continue;
                }
                if !matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)) {
                    continue;
                }
                let rename = matches!(event.kind, EventKind::Modify(ModifyKind::Name(_)));
                let maybe_directory = matches!(event.kind,
                    EventKind::Create(CreateKind::Folder | CreateKind::Any | CreateKind::Other)
                    | EventKind::Remove(RemoveKind::Folder | RemoveKind::Any | RemoveKind::Other)
                );
                for path in event.paths {
                    let Ok(relative) = path.strip_prefix(&root) else { continue };
                    if relative.components().any(|part| !matches!(part, Component::Normal(_))) {
                        continue;
                    }
                    let ignore_change = relative.file_name().is_some_and(|name| name == ".gitignore");
                    // Reconciling both sides of renames, even if only one side was reported
                    reconcile_all |= rename || ignore_change;
                    if rename || ignore_change || maybe_directory || parser::language_from_path(relative).is_some() {
                        paths.insert(relative.to_owned());
                        deadline = Instant::now() + DEBOUNCE;
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline), if !paths.is_empty() || retry_calls => {
                let _maintenance = maintenance.lock().await;
                if !paths.is_empty() {
                    match project::scan_paths(&root, &store, paths.clone(), reconcile_all, true).await {
                        Ok(_) => {
                            paths.clear();
                            reconcile_all = false;
                        }
                        Err(error) => tracing::warn!(error = %format_args!("{error:#}"), "watcher scan failed; will retry"),
                    }
                }
                retry_calls = if let Err(error) = project::resolve_call_graph(&store, false).await {
                    tracing::warn!(error = %format_args!("{error:#}"), "call-graph rebuild failed; will retry");
                    true
                } else {
                    false
                };
                if paths.is_empty() && !retry_calls
                    && let Some(embedding) = &embedding
                    && let Err(error) = project::refresh_embeddings(&store, embedding).await
                {
                    tracing::warn!(error = %format_args!("{error:#}"), "semantic embedding refresh failed after file batch");
                }
                deadline = Instant::now() + RETRY_DELAY;
            }
        }
    }
    tracing::debug!("watch loop exited");
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use notify::event::{AccessKind, Flag};

    use super::*;

    fn send_event(tx: &mpsc::UnboundedSender<notify::Result<Event>>, kind: EventKind, path: &Path) {
        tx.send(Ok(Event::new(kind).add_path(path.to_path_buf())))
            .unwrap();
    }

    async fn wait_for_files(store: &GraphStore, expected: &[&str]) {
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
        mpsc::UnboundedSender<notify::Result<Event>>,
    ) {
        let store = Arc::new(GraphStore::open(db_path, "test-model", 2).await.unwrap());
        let leader = Arc::new(LeaderGuard::try_acquire(db_path).unwrap().unwrap());
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(watch_loop(
            root.to_path_buf(),
            Arc::clone(&store),
            leader,
            Arc::new(Mutex::new(())),
            None,
            rx,
        ));
        (store, tx)
    }

    #[tokio::test]
    async fn native_watcher_reconciles_files_and_populated_directory_moves() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("project");
        fs::create_dir(&root).unwrap();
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

        let source = root.join("source.rs");
        fs::write(&source, "fn source() {}\n").unwrap();
        wait_for_files(&store, &["source.rs"]).await;
        assert_eq!(store.file_symbols("source.rs").await.unwrap().len(), 1);
        let renamed = root.join("renamed.rs");
        fs::rename(&source, &renamed).unwrap();
        wait_for_files(&store, &["renamed.rs"]).await;
        fs::remove_file(&renamed).unwrap();
        wait_for_files(&store, &[]).await;

        let outside = dir.path().join("incoming");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("lib.rs"), "fn moved() {}\n").unwrap();
        fs::rename(&outside, root.join("old.rs")).unwrap();
        wait_for_files(&store, &["old.rs/lib.rs"]).await;
        fs::rename(root.join("old.rs"), root.join("new")).unwrap();
        wait_for_files(&store, &["new/lib.rs"]).await;
        assert_eq!(
            store.file_symbols("new/lib.rs").await.unwrap()[0].fqn,
            "new/lib.rs::moved"
        );
        fs::remove_dir_all(root.join("new")).unwrap();
        wait_for_files(&store, &[]).await;
    }

    #[tokio::test]
    async fn rescan_and_backend_error_reconcile_missed_changes_without_following_links() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("project");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(dir.path().join("external.rs"), "fn external() {}\n").unwrap();
        let source = root.join("source.rs");
        fs::write(&source, "fn original() {}\n").unwrap();
        fs::write(root.join("sub/nested.rs"), "fn nested() {}\n").unwrap();
        let (store, tx) = start_watcher(&root, &dir.path().join("graph.db")).await;
        project::scan_project(&root, &root, &store, false)
            .await
            .unwrap();

        fs::remove_file(&source).unwrap();
        symlink(dir.path().join("external.rs"), &source).unwrap();
        fs::remove_dir_all(root.join("sub")).unwrap();
        symlink(dir.path(), root.join("sub")).unwrap();
        fs::write(root.join("missed.rs"), "fn missed() {}\n").unwrap();
        tx.send(Ok(
            Event::new(EventKind::Access(AccessKind::Any)).set_flag(Flag::Rescan)
        ))
        .unwrap();
        wait_for_files(&store, &["missed.rs"]).await;

        fs::write(root.join("late.rs"), "fn late() {}\n").unwrap();
        tx.send(Err(notify::Error::generic("test backend error")))
            .unwrap();
        wait_for_files(&store, &["missed.rs", "late.rs"]).await;
    }

    #[tokio::test]
    async fn nested_gitignore_events_reconcile_stale_rows_and_source_batches() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("project");
        let db_path = dir.path().join("graph.db");
        fs::create_dir_all(root.join("src/gen")).unwrap();
        let old = root.join("src/gen/old.rs");
        let keep = root.join("src/keep.rs");
        let gitignore = root.join("src/.gitignore");
        fs::write(&old, "fn old() {}\n").unwrap();
        fs::write(&keep, "fn keep() {}\n").unwrap();
        let (store, tx) = start_watcher(&root, &db_path).await;
        project::scan_project(&root, &root, &store, false)
            .await
            .unwrap();
        wait_for_files(&store, &["src/gen/old.rs", "src/keep.rs"]).await;

        fs::write(&gitignore, "gen/\n").unwrap();
        send_event(&tx, EventKind::Create(CreateKind::File), &gitignore);
        wait_for_files(&store, &["src/keep.rs"]).await;

        fs::write(&gitignore, "keep.rs\n").unwrap();
        send_event(&tx, EventKind::Modify(ModifyKind::Any), &gitignore);
        wait_for_files(&store, &["src/gen/old.rs"]).await;

        fs::remove_file(&gitignore).unwrap();
        send_event(&tx, EventKind::Remove(RemoveKind::File), &gitignore);
        wait_for_files(&store, &["src/gen/old.rs", "src/keep.rs"]).await;

        // Applying current ignore rules even when only a source event arrives
        fs::write(&gitignore, "gen/\n").unwrap();
        send_event(&tx, EventKind::Modify(ModifyKind::Any), &old);
        wait_for_files(&store, &["src/keep.rs"]).await;
    }
}
