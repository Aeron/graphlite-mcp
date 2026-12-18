use std::{
    collections::HashSet,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use anyhow::Result;
use notify::{
    Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{CreateKind, ModifyKind, RemoveKind},
};
use tokio::{sync::mpsc, time::Instant};

use super::project;
use crate::{parser, worker::ProjectHandle};

const DEBOUNCE: Duration = Duration::from_millis(500);
const MAX_BATCH_AGE: Duration = Duration::from_secs(2);
const MAX_PENDING_PATHS: usize = 1024;
const RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

struct Batch {
    paths: HashSet<PathBuf>,
    reconcile_all: bool,
    first_at: Instant,
    last_at: Instant,
}

impl Batch {
    fn deadline(&self) -> Instant {
        (self.first_at + MAX_BATCH_AGE).min(self.last_at + DEBOUNCE)
    }

    fn record_path(pending: &mut Option<Self>, path: &Path, reconcile_all: bool, now: Instant) {
        let batch = pending.get_or_insert_with(|| Self {
            paths: HashSet::new(),
            reconcile_all: false,
            first_at: now,
            last_at: now,
        });
        batch.last_at = batch.last_at.max(now);
        batch.reconcile_all |= reconcile_all;
        if batch.paths.contains(Path::new("")) || batch.paths.contains(path) {
            return;
        }
        if path.as_os_str().is_empty() || batch.paths.len() == MAX_PENDING_PATHS {
            // Forcing a full scan because dropped paths can have unchanged mtimes
            batch.paths = HashSet::from([PathBuf::new()]);
        } else {
            batch.paths.insert(path.to_owned());
        }
    }
}

struct EventSender {
    root: PathBuf,
    pending: Arc<Mutex<Option<Batch>>>,
    wake: mpsc::Sender<()>,
}

impl EventSender {
    fn send(&self, event: notify::Result<Event>, now: Instant) {
        let mut pending = self.pending.lock().unwrap();
        let was_empty = pending.is_none();
        record_event(&mut pending, &self.root, event, now);
        if was_empty && pending.is_some() {
            // Waking for new batches only because later events cannot shorten their deadline
            let _ = self.wake.try_send(());
        }
    }
}

pub(crate) struct Events {
    pending: Arc<Mutex<Option<Batch>>>,
    wake: mpsc::Receiver<()>,
}

impl Events {
    async fn ready(&mut self, retry_at: Option<Instant>) -> bool {
        loop {
            let batch_at = self.pending.lock().unwrap().as_ref().map(Batch::deadline);
            if let Some(deadline) = batch_at.into_iter().chain(retry_at).min() {
                if deadline <= Instant::now() {
                    return true;
                }
                tokio::select! {
                    _ = tokio::time::sleep_until(deadline) => {},
                    wake = self.wake.recv() => if wake.is_none() { return false; },
                }
            } else if self.wake.recv().await.is_none() {
                return false;
            }
        }
    }
}

fn event_channel(root: &Path) -> (EventSender, Events) {
    let pending = Arc::new(Mutex::new(None));
    let (tx, rx) = mpsc::channel(1);
    (
        EventSender {
            root: root.to_owned(),
            pending: Arc::clone(&pending),
            wake: tx,
        },
        Events { pending, wake: rx },
    )
}

/// Subscribes before publishing the project so watcher setup errors reach the client.
pub(crate) fn subscribe(root: &Path) -> Result<(RecommendedWatcher, Events)> {
    let (tx, rx) = event_channel(root);
    let mut watcher = RecommendedWatcher::new(
        move |event| tx.send(event, Instant::now()),
        Config::default(),
    )?;
    watcher.watch(root, RecursiveMode::Recursive)?;
    Ok((watcher, rx))
}

fn record_event(
    pending: &mut Option<Batch>,
    root: &Path,
    event: notify::Result<Event>,
    now: Instant,
) {
    let event = match event {
        Ok(event) => event,
        Err(error) => {
            tracing::warn!(%error, "watcher backend error; scheduling a project rescan");
            Batch::record_path(pending, Path::new(""), true, now);
            return;
        }
    };
    if event.need_rescan() || matches!(event.kind, EventKind::Any | EventKind::Other) {
        Batch::record_path(pending, Path::new(""), true, now);
        return;
    }
    if !matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    ) {
        return;
    }
    let rename = matches!(event.kind, EventKind::Modify(ModifyKind::Name(_)));
    let maybe_directory = matches!(
        event.kind,
        EventKind::Create(CreateKind::Folder | CreateKind::Any | CreateKind::Other)
            | EventKind::Remove(RemoveKind::Folder | RemoveKind::Any | RemoveKind::Other)
    );
    for path in event.paths {
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        if relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
        {
            continue;
        }
        let ignore_change = relative
            .file_name()
            .is_some_and(|name| name == ".gitignore");
        // Reconciling both sides of renames, even if only one side was reported
        if rename
            || ignore_change
            || maybe_directory
            || parser::language_from_path(relative).is_some()
        {
            Batch::record_path(pending, relative, rename || ignore_change, now);
        }
    }
}

pub(crate) async fn watch_loop(root: PathBuf, project: Weak<ProjectHandle>, mut rx: Events) {
    let mut paths = HashSet::new();
    let mut reconcile_all = false;
    let mut retry_at = None;
    let mut retry_delay = RETRY_DELAY;
    while rx.ready(retry_at).await {
        // Keeping the registry entry and writer lock alive only during a batch
        let Some(handle) = project.upgrade() else {
            break;
        };
        let _maintenance = handle.maintenance().lock().await;
        let store = handle.store();

        // Taking pending paths before the scan so later events start a separate batch
        let batch = rx.pending.lock().unwrap().take();
        if let Some(batch) = batch {
            if batch.paths.contains(Path::new("")) {
                paths = batch.paths;
            } else if !paths.contains(Path::new("")) {
                paths.extend(batch.paths);
            }
            reconcile_all |= batch.reconcile_all;
        }
        if !paths.is_empty() || reconcile_all {
            match project::scan_paths(&root, store, paths.clone(), reconcile_all, true).await {
                Ok(scan) => {
                    paths = scan.failed;
                    reconcile_all = !scan.walk_complete;
                }
                Err(error) => {
                    tracing::warn!(error = %format_args!("{error:#}"), "watcher scan failed; will retry");
                    // Bounding retained paths across repeated scan errors
                    if paths.len() > MAX_PENDING_PATHS {
                        paths = HashSet::from([PathBuf::new()]);
                    }
                }
            }
        }
        let retry_calls = if let Err(error) = project::resolve_call_graph(store, false).await {
            tracing::warn!(error = %format_args!("{error:#}"), "call-graph rebuild failed; will retry");
            true
        } else {
            false
        };
        if paths.is_empty() && !reconcile_all && !retry_calls {
            retry_at = None;
            retry_delay = RETRY_DELAY;
        } else {
            retry_at = Some(Instant::now() + retry_delay);
            retry_delay = (retry_delay * 2).min(MAX_RETRY_DELAY);
        }
    }
    tracing::debug!("watch loop exited");
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::{
        db::GraphStore,
        worker::{Registry, test_spec},
    };

    use notify::event::{AccessKind, Flag};

    use super::*;

    fn send_event(tx: &EventSender, kind: EventKind, path: &Path) {
        tx.send(
            Ok(Event::new(kind).add_path(path.to_path_buf())),
            Instant::now(),
        );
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

    async fn start_watcher(root: &Path, db_path: &Path) -> (Arc<ProjectHandle>, EventSender) {
        let handle = Registry::default()
            .project(&test_spec(root, db_path, false))
            .await
            .unwrap();
        let (tx, rx) = event_channel(root);
        tokio::spawn(watch_loop(root.to_path_buf(), Arc::downgrade(&handle), rx));
        (handle, tx)
    }

    #[tokio::test]
    async fn sustained_ignored_events_cannot_postpone_source_update() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("project");
        fs::create_dir_all(root.join("generated")).unwrap();
        fs::write(root.join(".gitignore"), "generated/\n").unwrap();
        let (handle, tx) = start_watcher(&root, &dir.path().join("graph.db")).await;
        let source = root.join("app.rs");
        let ignored = root.join("generated/code.rs");
        fs::write(&source, "fn app() {}\n").unwrap();

        // Advancing event timestamps without depending on host timer precision
        let interval = Duration::from_millis(150);
        let first = Instant::now() - 14 * interval;
        tx.send(
            Ok(Event::new(EventKind::Create(CreateKind::File)).add_path(source)),
            first,
        );
        for i in 1..=14 {
            fs::write(&ignored, format!("fn generated_{i}() {{}}\n")).unwrap();
            tx.send(
                Ok(Event::new(EventKind::Modify(ModifyKind::Any)).add_path(ignored.clone())),
                first + i * interval,
            );
        }
        {
            let pending = tx.pending.lock().unwrap();
            let batch = pending.as_ref().unwrap();
            assert_eq!(batch.deadline(), first + MAX_BATCH_AGE);
            assert!(batch.deadline() < batch.last_at + DEBOUNCE);
            assert_eq!(batch.paths.len(), 2);
        }
        wait_for_files(handle.store(), &["app.rs"]).await;
    }

    #[tokio::test]
    async fn bounded_overflow_forces_reconciliation_after_maintenance() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("project");
        fs::create_dir(&root).unwrap();
        let source = root.join("app.rs");
        let obsolete = root.join("obsolete.rs");
        fs::write(&source, "fn original() {}\n").unwrap();
        fs::write(&obsolete, "fn obsolete() {}\n").unwrap();
        let mtime = source.metadata().unwrap().modified().unwrap();
        let (handle, tx) = start_watcher(&root, &dir.path().join("graph.db")).await;
        let store = handle.store();
        let maintenance = handle.maintenance().lock().await;
        project::scan_project(&root, &root, store, false)
            .await
            .unwrap();

        let modify = EventKind::Modify(ModifyKind::Any);
        for i in 0..MAX_PENDING_PATHS {
            send_event(&tx, modify, &root.join(format!("generated/{i}.rs")));
        }
        send_event(&tx, modify, &root.join("generated/0.rs"));
        assert_eq!(
            tx.pending.lock().unwrap().as_ref().unwrap().paths.len(),
            MAX_PENDING_PATHS
        );

        fs::remove_file(&obsolete).unwrap();
        fs::write(&source, "fn updated() {}\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(mtime))
            .unwrap();
        send_event(&tx, modify, &source);
        let late = root.join("late.rs");
        fs::write(&late, "fn late() {}\n").unwrap();
        send_event(&tx, EventKind::Create(CreateKind::File), &late);
        assert_eq!(
            tx.pending.lock().unwrap().as_ref().unwrap().paths,
            HashSet::from([PathBuf::new()])
        );
        drop(maintenance);

        wait_for_files(store, &["app.rs", "late.rs"]).await;
        assert_eq!(
            store.file_symbols("app.rs").await.unwrap()[0].fqn,
            "app.rs::updated"
        );
    }

    #[tokio::test]
    async fn unread_wakeup_does_not_hide_a_batch_arriving_after_handoff() {
        let root = Path::new("project");
        let (tx, mut rx) = event_channel(root);
        let at = Instant::now() - MAX_BATCH_AGE;
        let kind = EventKind::Modify(ModifyKind::Any);
        tx.send(Ok(Event::new(kind).add_path(root.join("first.rs"))), at);
        assert!(rx.ready(None).await);
        let claimed = rx.pending.lock().unwrap().take().unwrap();
        assert!(claimed.paths.contains(Path::new("first.rs")));
        assert_eq!(tx.wake.capacity(), 0);

        tx.send(Ok(Event::new(kind).add_path(root.join("late.rs"))), at);
        assert!(rx.ready(None).await);
        let pending = rx.pending.lock().unwrap().take().unwrap();
        assert_eq!(pending.paths, HashSet::from([PathBuf::from("late.rs")]));
    }

    #[tokio::test]
    async fn native_watcher_reconciles_files_and_populated_directory_moves() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("project");
        fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let db_path = dir.path().join("graph.db");
        let handle = Registry::default()
            .project(&test_spec(&root, &db_path, true))
            .await
            .unwrap();
        let store = Arc::clone(handle.store());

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
        let (handle, tx) = start_watcher(&root, &dir.path().join("graph.db")).await;
        let store = Arc::clone(handle.store());
        project::scan_project(&root, &root, &store, false)
            .await
            .unwrap();

        fs::remove_file(&source).unwrap();
        symlink(dir.path().join("external.rs"), &source).unwrap();
        fs::remove_dir_all(root.join("sub")).unwrap();
        symlink(dir.path(), root.join("sub")).unwrap();
        fs::write(root.join("missed.rs"), "fn missed() {}\n").unwrap();
        tx.send(
            Ok(Event::new(EventKind::Access(AccessKind::Any)).set_flag(Flag::Rescan)),
            Instant::now(),
        );
        wait_for_files(&store, &["missed.rs"]).await;

        fs::write(root.join("late.rs"), "fn late() {}\n").unwrap();
        tx.send(
            Err(notify::Error::generic("test backend error")),
            Instant::now(),
        );
        wait_for_files(&store, &["missed.rs", "late.rs"]).await;
    }

    #[tokio::test]
    async fn rescan_retries_only_failed_files_even_with_unchanged_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        fs::create_dir(&root).unwrap();
        let (handle, tx) = start_watcher(&root, &dir.path().join("graph.db")).await;
        let store = handle.store();
        let legacy = root.join("legacy.py");
        fs::write(&legacy, "def old(): pass").unwrap();
        let mtime = legacy.metadata().unwrap().modified().unwrap();
        project::scan_project(&root, &root, store, false)
            .await
            .unwrap();
        let rewrite = |bytes: &[u8]| {
            fs::write(&legacy, bytes).unwrap();
            fs::File::options()
                .write(true)
                .open(&legacy)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(mtime))
                .unwrap();
        };
        rewrite(&[0xff]);
        fs::write(root.join("app.rs"), "fn healthy() {}").unwrap();
        send_event(&tx, EventKind::Any, &root);
        wait_for_files(store, &["legacy.py", "app.rs"]).await;

        // Repairing without a new event after the failed batch finishes
        let batch = handle.maintenance().lock().await;
        let healthy = store.file_symbols("app.rs").await.unwrap()[0].id;
        rewrite(b"def repaired(): pass");
        drop(batch);
        tokio::time::timeout(RETRY_DELAY + Duration::from_secs(4), async {
            while store.file_symbols("legacy.py").await.unwrap()[0].fqn != "legacy.py::repaired" {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        })
        .await
        .expect("same-mtime repair was not retried");
        let _batch = handle.maintenance().lock().await;
        assert_eq!(store.file_symbols("app.rs").await.unwrap()[0].id, healthy);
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
        let (handle, tx) = start_watcher(&root, &db_path).await;
        let store = Arc::clone(handle.store());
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
