use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::ErrorKind,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::SocketAddr,
    },
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, Weak},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use rmcp::{Peer, RoleClient, RoleServer, ServiceExt, service::RunningService};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{Mutex, Notify, RwLock, watch},
};

use crate::{
    config::Config,
    db::{GraphStore, LeaderGuard, types::GraphStats},
    indexer::{self, watcher},
    mcp::server::GraphServer,
};

const WORKER_PROTOCOL: u32 = 3;
const PROTOCOL_MISMATCH: &str = "protocol mismatch:";
const RESTART_PEERS: &str = "; restart all GraphLite peers with the same version";
const MAX_HANDSHAKE_BYTES: usize = 64 * 1024;
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(2);
const RECONNECT_DELAY: Duration = Duration::from_millis(100);
const PROJECT_PRUNE_INTERVAL: usize = 64;

/// Describes one project session without serializing unrelated process config.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct ProjectSpec {
    project_path: String,
    db_path: PathBuf,
    scan_on_start: bool,
    watch: bool,
}

impl ProjectSpec {
    /// Builds shared project settings from resolved client config.
    pub(crate) fn new(config: &Config, project_path: String) -> Self {
        Self {
            db_path: config.db_path_for(&project_path),
            project_path,
            scan_on_start: config.scan_on_start(),
            watch: config.watch(),
        }
    }

    fn ensure_compatible(&self, requested: &Self) -> Result<()> {
        if self == requested {
            return Ok(());
        }
        bail!(
            "project already open with different shared settings: {}",
            self.db_path.display()
        )
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct Handshake {
    protocol: u32,
    project: ProjectSpec,
}

#[derive(Debug, Deserialize)]
struct HandshakeEnvelope {
    protocol: u32,
    project: serde_json::Value,
}

#[derive(Debug, Deserialize, Serialize)]
struct HandshakeResponse {
    error: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct ProjectStats {
    startup: &'static str,
    #[serde(flatten)]
    graph: GraphStats,
}

/// Owns one opened database, watcher, and maintenance lane.
pub(crate) struct ProjectHandle {
    root: PathBuf,
    store: Arc<GraphStore>,
    maintenance: Arc<Mutex<()>>,
    startup: OnceLock<&'static str>,
    spec: ProjectSpec,
    _leader: LeaderGuard,
    _watcher: Option<notify::RecommendedWatcher>,
}

impl ProjectHandle {
    /// Returns project root selected by the client session.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Returns shared graph storage.
    pub(crate) fn store(&self) -> &Arc<GraphStore> {
        &self.store
    }

    /// Returns graph counts without waiting for startup maintenance.
    pub(crate) async fn stats(&self) -> Result<ProjectStats> {
        // Sampling first so an older snapshot cannot be labeled ready by a later commit
        let startup = self.startup.get().copied().unwrap_or("pending");
        let graph = self.store.stats().await?;
        Ok(ProjectStats { startup, graph })
    }

    /// Returns shared maintenance serialization.
    pub(crate) fn maintenance(&self) -> &Arc<Mutex<()>> {
        &self.maintenance
    }

    fn open_blocking(spec: ProjectSpec) -> Result<Arc<Self>> {
        let root = indexer::canonical_project_root(Path::new(&spec.project_path))?;
        let leader = LeaderGuard::try_acquire(&spec.db_path)?.ok_or_else(|| {
            anyhow!(
                "project database maintenance is owned by another process: {}",
                spec.db_path.display()
            )
        })?;

        // Running local SQLite setup off the executor despite its async interface
        let store = Arc::new(
            tokio::runtime::Handle::current()
                .block_on(GraphStore::open(&spec.db_path))
                .with_context(|| format!("opening graph store {}", spec.db_path.display()))?,
        );
        let maintenance = Arc::new(Mutex::new(()));

        let (watcher, events) = spec
            .watch
            .then(|| watcher::subscribe(&root))
            .transpose()?
            .unzip();

        let project = Arc::new(Self {
            root,
            store,
            maintenance,
            startup: OnceLock::new(),
            spec,
            _leader: leader,
            _watcher: watcher,
        });
        if let Some(events) = events {
            tokio::spawn(watcher::watch_loop(
                project.root.clone(),
                Arc::downgrade(&project),
                events,
            ));
        }
        tracing::info!(
            project = %project.spec.project_path,
            db = %project.spec.db_path.display(),
            watch = project.spec.watch,
            "shared project opened"
        );
        Ok(project)
    }

    // Keeping project ownership through detached startup maintenance
    async fn run_startup(self: Arc<Self>) {
        let _maintenance = self.maintenance.lock().await;
        let result = if self.spec.scan_on_start {
            indexer::index_project(&self.root, &self.root, &self.store, false)
                .await
                .map(|()| "ready")
        } else {
            indexer::resolve_call_graph(&self.store, false)
                .await
                .map(|()| "skipped")
        };
        self.startup.get_or_init(|| {
            result.unwrap_or_else(|error| {
                tracing::error!(error = %format_args!("{error:#}"), "startup maintenance failed");
                "failed"
            })
        });
    }
}

type ProjectOpenResult = Result<Arc<ProjectHandle>, Arc<dyn std::error::Error + Send + Sync>>;

#[cfg(test)]
type BeforeProjectOpen = Arc<dyn Fn(&ProjectSpec) + Send + Sync>;

enum ProjectEntry {
    Opening {
        spec: ProjectSpec,
        ready: watch::Receiver<Option<ProjectOpenResult>>,
    },
    Ready(Weak<ProjectHandle>),
}

#[derive(Default)]
struct ProjectEntries {
    handles: HashMap<PathBuf, ProjectEntry>,
    insertions_since_prune: usize,
}

/// Shares project resources inside the elected worker.
#[derive(Default)]
pub(crate) struct Registry {
    projects: Arc<Mutex<ProjectEntries>>,
    #[cfg(test)]
    before_open: Option<BeforeProjectOpen>,
}

impl Registry {
    /// Opens or reuses one project resource set.
    pub(crate) async fn project(&self, spec: &ProjectSpec) -> Result<Arc<ProjectHandle>> {
        let mut projects = self.projects.lock().await;
        let entry = projects.handles.get(&spec.db_path);
        let (mut ready, opened) = if let Some(ProjectEntry::Opening {
            spec: reserved,
            ready,
        }) = entry
        {
            reserved.ensure_compatible(spec)?;
            (ready.clone(), None)
        } else {
            if let Some(ProjectEntry::Ready(project)) = entry
                && let Some(project) = project.upgrade()
            {
                project.spec.ensure_compatible(spec)?;
                return Ok(project);
            }

            let (opened, ready) = watch::channel(None);
            projects.handles.insert(
                spec.db_path.clone(),
                ProjectEntry::Opening {
                    spec: spec.clone(),
                    ready: ready.clone(),
                },
            );
            (ready, Some(opened))
        };
        drop(projects);
        if let Some(opened) = opened {
            self.start_open(spec.clone(), opened);
        }

        ready
            .wait_for(Option::is_some)
            .await
            .context("project setup task stopped")?
            .as_ref()
            .expect("waited for a completed project")
            .clone()
            .map_err(anyhow::Error::new)
    }

    fn start_open(&self, spec: ProjectSpec, opened: watch::Sender<Option<ProjectOpenResult>>) {
        let projects = Arc::clone(&self.projects);
        let db_path = spec.db_path.clone();
        #[cfg(test)]
        let before_open = self.before_open.clone();

        // Keeping the reservation through setup even if every session times out
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                #[cfg(test)]
                if let Some(before_open) = before_open {
                    before_open(&spec);
                }
                let project = ProjectHandle::open_blocking(spec)?;
                tokio::spawn(Arc::clone(&project).run_startup());
                Ok(project)
            })
            .await
            .context("project setup task failed")
            .and_then(|result: Result<_>| result)
            .map_err(|error| Arc::from(error.into_boxed_dyn_error()));

            let mut projects = projects.lock().await;
            if let Ok(project) = &result {
                projects
                    .handles
                    .insert(db_path, ProjectEntry::Ready(Arc::downgrade(project)));

                // Amortizing the sweep while preserving active reservations
                projects.insertions_since_prune += 1;
                if projects.insertions_since_prune == PROJECT_PRUNE_INTERVAL {
                    projects.handles.retain(|_, entry| {
                        !matches!(entry, ProjectEntry::Ready(handle) if handle.strong_count() == 0)
                    });
                    projects.insertions_since_prune = 0;
                }
            } else {
                projects.handles.remove(&db_path);
            }
            drop(projects);
            let _ = opened.send(Some(result));
        });
    }
}

struct WorkerPaths {
    dir: PathBuf,
    socket: PathBuf,
    lock: PathBuf,
}

impl WorkerPaths {
    fn new(dir: PathBuf) -> Self {
        Self {
            socket: dir.join("worker.sock"),
            lock: dir.join("worker.lock"),
            dir,
        }
    }

    fn validate(&self) -> Result<()> {
        // Rejecting writable shared directories without changing existing storage permissions
        let metadata = std::fs::symlink_metadata(&self.dir)?;
        if !metadata.is_dir()
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.mode() & 0o022 != 0
        {
            bail!(
                "refusing untrusted shared worker database directory {}: expected a directory owned by the current user without group or other write permissions",
                self.dir.display()
            );
        }
        SocketAddr::from_pathname(&self.socket).with_context(|| {
            format!(
                "invalid shared worker socket path {}; use a shorter --db-dir",
                self.socket.display()
            )
        })?;
        Ok(())
    }
}

struct WorkerGuard {
    _file: File,
    socket: Option<PathBuf>,
}

impl WorkerGuard {
    fn try_acquire(path: &Path) -> Result<Option<Self>> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        match file.try_lock().map_err(std::io::Error::from) {
            Ok(()) => Ok(Some(Self {
                _file: file,
                socket: None,
            })),
            Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        // Unlinking before releasing the lock so a successor cannot lose its socket
        if let Some(socket) = &self.socket
            && let Err(error) = std::fs::remove_file(socket)
            && error.kind() != ErrorKind::NotFound
        {
            tracing::warn!(%error, socket = %socket.display(), "shared worker socket cleanup failed");
        }
    }
}

type ClientService = RunningService<RoleClient, ()>;

enum ConnectAttempt {
    Connected(ClientService),
    Rejected(String),
}

/// Maintains one reconnecting MCP client to the elected worker.
pub(crate) struct Remote {
    paths: WorkerPaths,
    project: ProjectSpec,
    peer: RwLock<Option<Peer<RoleClient>>>,
    failure: RwLock<Option<String>>,
    changed: Notify,
}

impl Remote {
    /// Connects to the current worker, electing this process when needed.
    pub(crate) async fn connect(db_dir: PathBuf, project: ProjectSpec) -> Result<Arc<Self>> {
        let remote = Arc::new(Self {
            paths: WorkerPaths::new(db_dir),
            project,
            peer: RwLock::new(None),
            failure: RwLock::new(None),
            changed: Notify::new(),
        });
        let service = remote.connect_or_elect().await?;
        remote.install(&service).await;
        tokio::spawn(Arc::clone(&remote).monitor(service));
        Ok(remote)
    }

    /// Returns current worker peer, waiting briefly through promotion.
    pub(crate) async fn peer(&self) -> Result<Peer<RoleClient>> {
        tokio::time::timeout(CONNECT_TIMEOUT, async {
            loop {
                let notified = self.changed.notified();
                if let Some(peer) = self.peer.read().await.clone() {
                    return Ok(peer);
                }
                if let Some(error) = self.failure.read().await.clone() {
                    return Err(anyhow!(error));
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| anyhow!("shared worker unavailable after {CONNECT_TIMEOUT:?}"))?
    }

    async fn install(&self, service: &ClientService) {
        *self.failure.write().await = None;
        *self.peer.write().await = Some(service.peer().clone());
        self.changed.notify_waiters();
    }

    async fn monitor(self: Arc<Self>, mut service: ClientService) {
        loop {
            let result = service.waiting().await;
            *self.peer.write().await = None;
            self.changed.notify_waiters();
            tracing::warn!(?result, "shared worker connection closed; re-electing");

            loop {
                match self.connect_or_elect().await {
                    Ok(next) => {
                        service = next;
                        self.install(&service).await;
                        break;
                    }
                    Err(error) => {
                        *self.failure.write().await = Some(format!("{error:#}"));
                        self.changed.notify_waiters();
                        tracing::warn!(error = %format_args!("{error:#}"), "shared worker reconnect failed");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        }
    }

    async fn connect_or_elect(&self) -> Result<ClientService> {
        self.paths.validate()?;
        let started = Instant::now();
        let mut last_error: String;

        loop {
            match tokio::time::timeout(CONNECT_ATTEMPT_TIMEOUT, self.connect_once()).await {
                Ok(Ok(ConnectAttempt::Connected(service))) => {
                    tracing::info!(
                        project = %self.project.project_path,
                        "connected to shared worker"
                    );
                    return Ok(service);
                }
                Ok(Ok(ConnectAttempt::Rejected(mut error))) => {
                    if error.starts_with(PROTOCOL_MISMATCH) && !error.ends_with(RESTART_PEERS) {
                        error.push_str(RESTART_PEERS);
                    }
                    bail!("shared worker rejected project: {error}");
                }
                Ok(Err(error)) => last_error = format!("{error:#}"),
                Err(_) => {
                    last_error = format!("connection attempt exceeded {CONNECT_ATTEMPT_TIMEOUT:?}");
                }
            }

            if let Some(guard) = WorkerGuard::try_acquire(&self.paths.lock)? {
                start_worker(&self.paths, guard)?;
                continue;
            }
            if started.elapsed() >= CONNECT_TIMEOUT {
                return Err(anyhow!(
                    "timed out connecting to shared worker at {}: {}",
                    self.paths.socket.display(),
                    last_error
                ));
            }
            tokio::time::sleep(RECONNECT_DELAY).await;
        }
    }

    async fn connect_once(&self) -> Result<ConnectAttempt> {
        let mut stream = UnixStream::connect(&self.paths.socket).await?;
        validate_peer(&stream)?;
        write_frame(
            &mut stream,
            &Handshake {
                protocol: WORKER_PROTOCOL,
                project: self.project.clone(),
            },
        )
        .await?;
        let response: HandshakeResponse = read_frame(&mut stream).await?;
        if let Some(error) = response.error {
            return Ok(ConnectAttempt::Rejected(error));
        }
        Ok(ConnectAttempt::Connected(().serve(stream).await?))
    }
}

fn start_worker(paths: &WorkerPaths, mut guard: WorkerGuard) -> Result<()> {
    match std::fs::symlink_metadata(&paths.socket) {
        Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(&paths.socket)?,
        Ok(_) => bail!(
            "refusing to replace non-socket worker path: {}",
            paths.socket.display()
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    let listener = UnixListener::bind(&paths.socket)
        .with_context(|| format!("binding shared worker socket {}", paths.socket.display()))?;
    guard.socket = Some(paths.socket.clone());
    std::fs::set_permissions(&paths.socket, std::fs::Permissions::from_mode(0o600))?;
    let registry = Arc::new(Registry::default());
    tracing::info!(socket = %paths.socket.display(), "shared worker elected");

    tokio::spawn(async move {
        let _guard = guard;
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let registry = Arc::clone(&registry);
                    tokio::spawn(async move {
                        if let Err(error) = serve_connection(stream, registry).await {
                            tracing::warn!(error = %format_args!("{error:#}"), "shared worker session failed");
                        }
                    });
                }
                Err(error) => {
                    tracing::warn!(%error, "shared worker accept failed; retrying");
                    tokio::time::sleep(RECONNECT_DELAY).await;
                }
            }
        }
    });
    Ok(())
}

fn validate_peer(stream: &UnixStream) -> Result<()> {
    // Checking credentials because BSD systems do not enforce socket permission bits
    if stream.peer_cred()?.uid() != rustix::process::geteuid().as_raw() {
        bail!("refusing shared worker peer owned by another user");
    }
    Ok(())
}

async fn serve_connection(stream: UnixStream, registry: Arc<Registry>) -> Result<()> {
    let service = tokio::time::timeout(CONNECT_ATTEMPT_TIMEOUT, start_session(stream, registry))
        .await
        .context("shared worker session setup timed out")??;
    if let Some(service) = service {
        let result = service.waiting().await;
        tracing::debug!(?result, "shared worker session stopped");
    }
    Ok(())
}

async fn start_session(
    mut stream: UnixStream,
    registry: Arc<Registry>,
) -> Result<Option<RunningService<RoleServer, GraphServer>>> {
    validate_peer(&stream)?;
    let handshake: HandshakeEnvelope = read_frame(&mut stream).await?;
    if handshake.protocol != WORKER_PROTOCOL {
        write_frame(
            &mut stream,
            &HandshakeResponse {
                error: Some(format!(
                    "{PROTOCOL_MISMATCH} worker {WORKER_PROTOCOL}, client {}{RESTART_PEERS}",
                    handshake.protocol
                )),
            },
        )
        .await?;
        return Ok(None);
    }

    let project_spec: ProjectSpec = serde_json::from_value(handshake.project)?;
    let project = match registry.project(&project_spec).await {
        Ok(project) => project,
        Err(error) => {
            write_frame(
                &mut stream,
                &HandshakeResponse {
                    error: Some(format!("{error:#}")),
                },
            )
            .await?;
            return Ok(None);
        }
    };
    write_frame(&mut stream, &HandshakeResponse { error: None }).await?;
    Ok(Some(GraphServer::new(project).serve(stream).await?))
}

async fn write_frame<T: Serialize>(stream: &mut UnixStream, value: &T) -> Result<()> {
    let body = serde_json::to_vec(value)?;
    if body.len() > MAX_HANDSHAKE_BYTES {
        bail!("shared worker handshake is too large");
    }
    stream.write_u32(body.len() as u32).await?;
    stream.write_all(&body).await?;
    stream.flush().await?;
    Ok(())
}

async fn read_frame<T: DeserializeOwned>(stream: &mut UnixStream) -> Result<T> {
    let len = stream.read_u32().await? as usize;
    if len == 0 || len > MAX_HANDSHAKE_BYTES {
        bail!("invalid shared worker handshake length: {len}");
    }
    let mut body = vec![0; len];
    stream.read_exact(&mut body).await?;
    Ok(serde_json::from_slice(&body)?)
}

#[cfg(test)]
pub(crate) fn test_spec(root: &Path, db_path: &Path, watch: bool) -> ProjectSpec {
    ProjectSpec {
        project_path: root.to_string_lossy().into_owned(),
        db_path: db_path.to_owned(),
        scan_on_start: false,
        watch,
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn worker_lock_has_one_owner_and_promotes_after_drop() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("worker.lock");
        let first = WorkerGuard::try_acquire(&path).unwrap().unwrap();
        assert!(WorkerGuard::try_acquire(&path).unwrap().is_none());
        drop(first);
        assert!(WorkerGuard::try_acquire(&path).unwrap().is_some());
    }

    #[tokio::test]
    async fn failed_election_preserves_non_socket_paths() {
        let db_dir = tempfile::tempdir_in("/tmp").unwrap();
        let paths = WorkerPaths::new(db_dir.path().to_path_buf());
        let target = db_dir.path().join("keep");
        std::fs::write(&target, b"keep").unwrap();

        for symlink in [false, true] {
            if symlink {
                std::os::unix::fs::symlink(&target, &paths.socket).unwrap();
            } else {
                std::fs::write(&paths.socket, b"keep").unwrap();
            }
            let guard = WorkerGuard::try_acquire(&paths.lock).unwrap().unwrap();
            let error = start_worker(&paths, guard).unwrap_err();

            assert!(error.to_string().contains("refusing to replace non-socket"));
            assert_eq!(std::fs::read(&paths.socket).unwrap(), b"keep");
            assert_eq!(
                std::fs::symlink_metadata(&paths.socket)
                    .unwrap()
                    .is_symlink(),
                symlink
            );
            assert!(WorkerGuard::try_acquire(&paths.lock).unwrap().is_some());
            std::fs::remove_file(&paths.socket).unwrap();
        }
    }

    #[test]
    fn worker_paths_stay_in_database_directory() {
        let db_dir = tempdir().unwrap();
        let paths = WorkerPaths::new(db_dir.path().to_path_buf());

        assert_eq!(paths.socket, db_dir.path().join("worker.sock"));
        assert_eq!(paths.lock, db_dir.path().join("worker.lock"));
    }

    #[test]
    fn database_directory_accepts_safe_modes_without_changing_them() {
        let db_dir = tempfile::tempdir_in("/tmp").unwrap();
        let paths = WorkerPaths::new(db_dir.path().to_path_buf());
        for mode in [0o700, 0o750, 0o755] {
            std::fs::set_permissions(db_dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
            paths.validate().unwrap();
            paths.validate().unwrap();

            assert_eq!(
                std::fs::metadata(db_dir.path()).unwrap().mode() & 0o777,
                mode
            );
        }
    }

    #[test]
    fn socket_path_rejects_long_database_directory() {
        let db_dir = tempdir().unwrap();
        let dir = db_dir.path().join("x".repeat(200));
        std::fs::create_dir(&dir).unwrap();
        let paths = WorkerPaths::new(dir);

        let error = paths.validate().unwrap_err();
        assert!(error.to_string().contains("use a shorter --db-dir"));
        assert!(!paths.lock.exists());
    }

    #[tokio::test]
    async fn connection_rejects_writable_database_directory_before_handshake() {
        for mode in [0o777, 0o770, 0o707] {
            let project = tempdir().unwrap();
            let db_dir = tempfile::tempdir_in("/tmp").unwrap();
            let paths = WorkerPaths::new(db_dir.path().to_path_buf());
            let dir = db_dir.path();
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
            let listener = UnixListener::bind(&paths.socket).unwrap();

            let error = Remote::connect(
                db_dir.path().to_path_buf(),
                spec(project.path(), db_dir.path()),
            )
            .await
            .err()
            .expect("writable database directory must be rejected");

            assert!(
                error
                    .to_string()
                    .contains("untrusted shared worker database directory")
            );
            assert_eq!(std::fs::metadata(dir).unwrap().mode() & 0o777, mode);
            assert!(
                tokio::time::timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn connection_rejects_symlinked_database_directory_before_handshake() {
        let project = tempdir().unwrap();
        let base = tempfile::tempdir_in("/tmp").unwrap();
        let db_dir = base.path().join("db");
        let target = tempfile::tempdir_in("/tmp").unwrap();
        let paths = WorkerPaths::new(db_dir.clone());
        let dir = db_dir.as_path();
        std::os::unix::fs::symlink(target.path(), dir).unwrap();
        let listener = UnixListener::bind(&paths.socket).unwrap();

        let error = Remote::connect(db_dir.clone(), spec(project.path(), &db_dir))
            .await
            .err()
            .expect("symlinked database directory must be rejected");

        assert!(
            error
                .to_string()
                .contains("untrusted shared worker database directory")
        );
        assert!(std::fs::symlink_metadata(dir).unwrap().is_symlink());
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
    }

    #[test]
    fn database_directory_rejects_files_and_dangling_symlinks() {
        let base = tempdir().unwrap();
        let paths = WorkerPaths::new(base.path().join("db"));
        std::fs::write(&paths.dir, b"").unwrap();
        assert!(paths.validate().is_err());
        std::fs::remove_file(&paths.dir).unwrap();

        std::os::unix::fs::symlink(base.path().join("missing"), &paths.dir).unwrap();
        assert!(paths.validate().is_err());
    }

    #[tokio::test]
    async fn worker_bounds_both_frame_and_service_setup() {
        let project = tempdir().unwrap();
        let db_dir = tempdir().unwrap();
        let request = Handshake {
            protocol: WORKER_PROTOCOL,
            project: spec(project.path(), db_dir.path()),
        };
        let stall = async |send_handshake| {
            let (mut client, worker) = UnixStream::pair().unwrap();
            let serving = tokio::spawn(serve_connection(worker, Arc::new(Registry::default())));
            tokio::time::timeout(CONNECT_ATTEMPT_TIMEOUT + Duration::from_secs(1), async {
                if send_handshake {
                    write_frame(&mut client, &request).await.unwrap();
                    let response: HandshakeResponse = read_frame(&mut client).await.unwrap();
                    assert!(response.error.is_none(), "{response:?}");
                }
                let error = serving.await.unwrap().unwrap_err();
                assert!(
                    error.to_string().contains("session setup timed out"),
                    "{error:#}"
                );
                assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
            })
            .await
            .expect("worker did not close stalled setup");
        };
        tokio::join!(stall(false), stall(true));
    }

    #[tokio::test]
    async fn previous_protocol_gets_mismatch_before_project_decoding() {
        let request = serde_json::json!({"protocol": WORKER_PROTOCOL - 1, "project": {}});
        let (mut client, server) = UnixStream::pair().unwrap();
        let registry = Arc::new(Registry::default());
        let serving = tokio::spawn(serve_connection(server, registry));

        write_frame(&mut client, &request).await.unwrap();
        let response: HandshakeResponse = read_frame(&mut client).await.unwrap();
        let expected = format!(
            "protocol mismatch: worker {WORKER_PROTOCOL}, client {}{RESTART_PEERS}",
            WORKER_PROTOCOL - 1
        );

        assert_eq!(response.error.as_deref(), Some(expected.as_str()));
        serving.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn client_adds_restart_guidance_for_an_older_worker() {
        let project = tempdir().unwrap();
        let db_dir = tempfile::tempdir_in("/tmp").unwrap();
        let paths = WorkerPaths::new(db_dir.path().to_owned());
        let listener = UnixListener::bind(&paths.socket).unwrap();
        let mismatch = format!(
            "protocol mismatch: worker {}, client {WORKER_PROTOCOL}",
            WORKER_PROTOCOL - 1
        );
        let expected = format!("shared worker rejected project: {mismatch}{RESTART_PEERS}");
        let old_worker = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request: Handshake = read_frame(&mut stream).await.unwrap();
            assert_eq!(request.protocol, WORKER_PROTOCOL);
            write_frame(
                &mut stream,
                &HandshakeResponse {
                    error: Some(mismatch),
                },
            )
            .await
            .unwrap();
        });
        let error = Remote::connect(
            db_dir.path().to_owned(),
            spec(project.path(), db_dir.path()),
        )
        .await
        .err()
        .expect("incompatible worker accepted");
        assert_eq!(error.to_string(), expected);
        old_worker.await.unwrap();
    }

    #[tokio::test]
    async fn handshake_rejection_preserves_error_chain() {
        let project = tempdir().unwrap();
        let db_dir = tempdir().unwrap();
        let project_spec = spec(project.path(), db_dir.path());
        let db = libsql::Builder::new_local(&project_spec.db_path)
            .build()
            .await
            .unwrap();
        db.connect()
            .unwrap()
            .execute("pragma user_version = 2", ())
            .await
            .unwrap();
        let (mut client, server) = UnixStream::pair().unwrap();
        let registry = Arc::new(Registry::default());
        let serving = tokio::spawn(serve_connection(server, Arc::clone(&registry)));

        write_frame(
            &mut client,
            &Handshake {
                protocol: WORKER_PROTOCOL,
                project: project_spec.clone(),
            },
        )
        .await
        .unwrap();
        let response: HandshakeResponse = read_frame(&mut client).await.unwrap();
        let error = response.error.expect("expected project rejection");

        assert!(error.contains("opening graph store"), "{error}");
        assert!(
            error.contains("unsupported graph database schema version 2"),
            "{error}"
        );
        assert!(
            error.contains("use a compatible GraphLite version or a fresh --db-dir and reindex"),
            "{error}"
        );
        serving.await.unwrap().unwrap();

        db.connect()
            .unwrap()
            .execute("pragma user_version = 0", ())
            .await
            .unwrap();
        registry.project(&project_spec).await.unwrap();
    }

    #[tokio::test]
    async fn reconnect_to_ready_project_during_delayed_open() {
        let project = tempdir().unwrap();
        let db_dir = tempdir().unwrap();
        let ready = spec(project.path(), db_dir.path());
        let other_project = tempdir().unwrap();
        let delayed = test_spec(
            other_project.path(),
            &db_dir.path().join("delayed.db"),
            true,
        );

        let (entered, opening) = tokio::sync::oneshot::channel();
        let (release, paused) = std::sync::mpsc::channel();
        let gate = std::sync::Mutex::new(Some((entered, paused)));
        let delayed_db = delayed.db_path.clone();
        let registry = Arc::new(Registry {
            before_open: Some(Arc::new(move |spec| {
                if spec.db_path == delayed_db {
                    let (entered, paused) = gate.lock().unwrap().take().expect("duplicate setup");
                    entered.send(()).unwrap();
                    paused.recv_timeout(CONNECT_TIMEOUT).unwrap();
                }
            })),
            ..Registry::default()
        });
        let _active = registry.project(&ready).await.unwrap();
        let connect = async |project| {
            let (mut client, server) = UnixStream::pair().unwrap();
            let serving = tokio::spawn(serve_connection(server, Arc::clone(&registry)));
            write_frame(
                &mut client,
                &Handshake {
                    protocol: WORKER_PROTOCOL,
                    project,
                },
            )
            .await
            .unwrap();
            (client, serving)
        };
        let (mut stalled, serving) = connect(delayed.clone()).await;
        tokio::time::timeout(CONNECT_ATTEMPT_TIMEOUT, opening)
            .await
            .expect("delayed setup did not start")
            .unwrap();

        let (mut reconnecting, reconnected) = connect(ready).await;
        let response: HandshakeResponse =
            tokio::time::timeout(CONNECT_ATTEMPT_TIMEOUT, read_frame(&mut reconnecting))
                .await
                .expect("delayed setup blocked reconnect")
                .unwrap();
        assert!(response.error.is_none(), "{response:?}");
        reconnected.abort();

        let error = tokio::time::timeout(CONNECT_ATTEMPT_TIMEOUT + Duration::from_secs(1), serving)
            .await
            .expect("worker did not close stalled setup")
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("session setup timed out"));
        assert_eq!(stalled.read(&mut [0]).await.unwrap(), 0);

        let mut incompatible = delayed.clone();
        incompatible.watch = false;
        let error = registry.project(&incompatible).await.err().unwrap();
        assert!(error.to_string().contains("different shared settings"));

        let waiting =
            async { tokio::join!(registry.project(&delayed), registry.project(&delayed)) };
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            _ = &mut waiting => panic!("retry completed while setup was blocked"),
            _ = std::future::ready(()) => {}
        }
        release.send(()).unwrap();
        let (first, second) = tokio::time::timeout(CONNECT_ATTEMPT_TIMEOUT, waiting)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&first.unwrap(), &second.unwrap()));
    }

    #[tokio::test]
    async fn registry_reuses_only_compatible_project_handles() {
        let project = tempdir().unwrap();
        let db_dir = tempdir().unwrap();
        let mut spec = spec(project.path(), db_dir.path());
        let registry = Registry::default();
        let first = registry.project(&spec).await.unwrap();
        let second = registry.project(&spec).await.unwrap();
        assert!(Arc::ptr_eq(&first, &second));

        spec.scan_on_start = true;
        let error = registry.project(&spec).await.err().unwrap();
        assert!(error.to_string().contains("different shared settings"));
    }

    #[tokio::test]
    async fn stats_distinguish_partial_startup_from_published_calls() {
        let root = tempdir().unwrap();
        let db = tempdir().unwrap();
        let mut spec = spec(root.path(), db.path());
        spec.scan_on_start = true;
        let handle = tokio::task::spawn_blocking(move || ProjectHandle::open_blocking(spec))
            .await
            .unwrap()
            .unwrap();

        // Holding startup while staging a partial snapshot
        let barrier = handle.maintenance().try_lock().unwrap();
        tokio::spawn(Arc::clone(&handle).run_startup());
        let root = handle.root();
        std::fs::write(root.join("a.rs"), "fn caller() { target(); }").unwrap();
        indexer::scan_project(root, root, handle.store(), false)
            .await
            .unwrap();
        std::fs::write(root.join("b.rs"), "fn target() {}").unwrap();
        let partial = handle.stats().await.unwrap();
        assert_eq!(partial.startup, "pending");
        assert_eq!(partial.graph.total_files, 1);
        assert!(!partial.graph.calls_current);
        drop(barrier);

        tokio::time::timeout(Duration::from_secs(5), async {
            while handle.startup.get().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let complete = handle.stats().await.unwrap();
        assert_eq!(complete.startup, "ready");
        assert_eq!(complete.graph.total_files, 2);
        assert!(complete.graph.calls_current);
        assert_eq!(
            handle
                .store()
                .callees("a.rs::caller")
                .await
                .unwrap()
                .rows
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn reopening_during_a_watcher_batch_reuses_the_live_project() {
        let root = tempdir().unwrap();
        let db = tempdir().unwrap();
        let mut spec = spec(root.path(), db.path());
        spec.watch = true;
        let registry = Registry::default();
        let project = registry.project(&spec).await.unwrap();
        let weak = Arc::downgrade(&project);
        tokio::time::timeout(Duration::from_secs(8), async {
            // Waiting for startup to release its handle before blocking the watcher
            while weak.strong_count() != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let barrier = Arc::clone(&project.maintenance).lock_owned().await;
            std::fs::write(root.path().join("change.rs"), "fn changed() {}").unwrap();
            while weak.strong_count() == 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            drop(project);
            let reopened = registry.project(&spec).await.unwrap();
            assert!(weak.ptr_eq(&Arc::downgrade(&reopened)));
            assert!(LeaderGuard::try_acquire(&spec.db_path).unwrap().is_none());

            // Listing tools must not wait for the blocked scan
            let (upstream, downstream) = tokio::io::duplex(4096);
            let server = GraphServer::new(reopened);
            let (worker, client) = tokio::join!(server.serve(upstream), ().serve(downstream));
            let _worker = worker.unwrap();
            let client = client.unwrap();
            assert_eq!(client.peer().list_tools(None).await.unwrap().tools.len(), 9);
            drop(barrier);
        })
        .await
        .expect("watcher did not retain the project or blocked tool listing");
    }

    #[tokio::test]
    async fn registry_prunes_expired_projects_and_keeps_live_handles() {
        let project = tempdir().unwrap();
        let db_dir = tempdir().unwrap();
        let active = spec(project.path(), db_dir.path());
        let registry = Registry::default();
        let handle = registry.project(&active).await.unwrap();

        let mut stale = Vec::new();
        let mut other = active.clone();
        for index in 1..PROJECT_PRUNE_INTERVAL - 1 {
            other.db_path = db_dir.path().join(format!("stale-{index}.db"));
            stale.push(Arc::downgrade(&registry.project(&other).await.unwrap()));
        }
        // Waiting until detached startup jobs release the stale handles
        tokio::time::timeout(Duration::from_secs(5), async {
            while stale.iter().any(|handle| handle.strong_count() > 0) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("startup jobs did not release project handles");
        assert!(Arc::ptr_eq(
            &handle,
            &registry.project(&active).await.unwrap()
        ));
        assert_eq!(
            registry.projects.lock().await.handles.len(),
            PROJECT_PRUNE_INTERVAL - 1
        );

        other.db_path = db_dir.path().join("new.db");
        let newest = registry.project(&other).await.unwrap();
        assert_eq!(registry.projects.lock().await.handles.len(), 2);
        assert!(Arc::ptr_eq(
            &handle,
            &registry.project(&active).await.unwrap()
        ));
        assert!(Arc::ptr_eq(
            &newest,
            &registry.project(&other).await.unwrap()
        ));
    }

    #[tokio::test]
    async fn election_replaces_unresponsive_socket_when_lock_is_available() {
        let project = tempdir().unwrap();
        let db_dir = tempfile::tempdir_in("/tmp").unwrap();
        let paths = WorkerPaths::new(db_dir.path().to_path_buf());

        let listener = UnixListener::bind(&paths.socket).unwrap();
        let stalled = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let remote = tokio::time::timeout(
            Duration::from_secs(5),
            Remote::connect(
                db_dir.path().to_path_buf(),
                spec(project.path(), db_dir.path()),
            ),
        )
        .await
        .unwrap()
        .unwrap();

        assert!(remote.peer().await.is_ok());
        stalled.abort();
    }

    fn spec(project: &Path, db_dir: &Path) -> ProjectSpec {
        test_spec(project, &db_dir.join("project.db"), false)
    }
}
