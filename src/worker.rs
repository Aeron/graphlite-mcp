use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::ErrorKind,
    num::NonZeroUsize,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::SocketAddr,
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex, Weak},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use rmcp::{Peer, RoleClient, ServiceExt, service::RunningService};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{Mutex, Notify, RwLock},
};

use crate::{
    config::{Config, EmbeddingModel},
    db::{GraphStore, LeaderGuard},
    embedding::EmbeddingService,
    indexer::{self, watcher::FileWatcher},
    mcp::server::GraphServer,
};

const WORKER_PROTOCOL: u32 = 1;
const MAX_HANDSHAKE_BYTES: usize = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(2);
const RECONNECT_DELAY: Duration = Duration::from_millis(100);

/// Describes one project session without serializing unrelated process config.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct ProjectSpec {
    project_path: String,
    db_path: PathBuf,
    scan_on_start: bool,
    watch: bool,
    no_semantic_search: bool,
    embedding_model: EmbeddingModel,
    embedding_max_batch_size: NonZeroUsize,
    embedding_cache_dir: PathBuf,
}

impl ProjectSpec {
    /// Builds shared project settings from resolved client config.
    pub(crate) fn new(config: &Config, project_path: String) -> Self {
        Self {
            db_path: config.db_path_for(&project_path),
            project_path,
            scan_on_start: config.scan_on_start,
            watch: config.watch,
            no_semantic_search: config.no_semantic_search,
            embedding_model: config.embedding_model,
            embedding_max_batch_size: config.embedding_max_batch_size,
            embedding_cache_dir: config.embedding_cache_dir(),
        }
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

/// Owns one opened database, watcher, and maintenance lane.
pub(crate) struct ProjectHandle {
    root: PathBuf,
    store: Arc<GraphStore>,
    maintenance: Arc<Mutex<()>>,
    embedding: Option<Arc<SharedEmbedding>>,
    spec: ProjectSpec,
    _leader: Arc<LeaderGuard>,
    _watcher: Option<FileWatcher>,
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

    /// Returns shared maintenance serialization.
    pub(crate) fn maintenance(&self) -> &Arc<Mutex<()>> {
        &self.maintenance
    }

    /// Returns shared embedding service when semantic search is enabled.
    pub(crate) fn embedding(&self) -> Option<&EmbeddingService> {
        self.embedding.as_ref().map(|shared| &shared.service)
    }

    fn ensure_compatible(&self, requested: &ProjectSpec) -> Result<()> {
        if &self.spec == requested {
            return Ok(());
        }
        bail!(
            "project already open with different shared settings: {}",
            self.spec.db_path.display()
        )
    }
}

struct SharedEmbedding {
    service: EmbeddingService,
    cache_dir: PathBuf,
}

impl SharedEmbedding {
    fn compatible(
        &self,
        cache_dir: &Path,
        model: EmbeddingModel,
        batch_size: NonZeroUsize,
    ) -> bool {
        self.cache_dir == cache_dir
            && self.service.batch_size() == model.max_batch_size().min(batch_size.get())
    }
}

/// Shares project and model resources inside the elected worker.
#[derive(Default)]
pub(crate) struct Registry {
    projects: Mutex<HashMap<PathBuf, Weak<ProjectHandle>>>,
    models: StdMutex<HashMap<EmbeddingModel, Weak<SharedEmbedding>>>,
}

impl Registry {
    /// Opens or reuses one project resource set.
    pub(crate) async fn project(&self, spec: &ProjectSpec) -> Result<Arc<ProjectHandle>> {
        let mut projects = self.projects.lock().await;
        if let Some(project) = projects.get(&spec.db_path).and_then(Weak::upgrade) {
            project.ensure_compatible(spec)?;
            return Ok(project);
        }

        let embedding = if spec.no_semantic_search {
            None
        } else {
            Some(self.embedding(spec)?)
        };
        let leader = LeaderGuard::try_acquire(&spec.db_path)?.ok_or_else(|| {
            anyhow!(
                "project database maintenance is owned by another process: {}",
                spec.db_path.display()
            )
        })?;
        let leader = Arc::new(leader);
        let model = spec.embedding_model;
        let fastembed_model = model.into();
        let dimensions = fastembed::TextEmbedding::get_model_info(&fastembed_model)
            .map_err(|error| anyhow!("configured embedding model is not supported: {error}"))?
            .dim;
        let store = Arc::new(
            GraphStore::open(&spec.db_path, &model.to_string(), dimensions)
                .await
                .with_context(|| format!("opening graph store {}", spec.db_path.display()))?,
        );
        let root = PathBuf::from(&spec.project_path);
        let maintenance = Arc::new(Mutex::new(()));

        let watcher = if spec.watch {
            Some(FileWatcher::spawn(
                root.clone(),
                Arc::clone(&store),
                Arc::clone(&leader),
                Arc::clone(&maintenance),
                embedding.as_ref().map(|shared| shared.service.clone()),
            )?)
        } else {
            None
        };

        let project = Arc::new(ProjectHandle {
            root,
            store,
            maintenance,
            embedding,
            spec: spec.clone(),
            _leader: leader,
            _watcher: watcher,
        });
        projects.insert(spec.db_path.clone(), Arc::downgrade(&project));

        // Keeping project ownership through detached startup maintenance
        if spec.scan_on_start || project.embedding.is_some() {
            let scan_on_start = spec.scan_on_start;
            let project = Arc::clone(&project);
            tokio::spawn(async move {
                let _maintenance = project.maintenance.lock().await;
                let changed = if scan_on_start {
                    match indexer::scan_project(&project.root, &project.root, &project.store).await
                    {
                        Ok(changed) => changed,
                        Err(error) => {
                            tracing::error!(error = %format_args!("{error:#}"), "background scan failed");
                            false
                        }
                    }
                } else {
                    false
                };
                if changed && let Err(error) = indexer::resolve_call_graph(&project.store).await {
                    tracing::error!(error = %format_args!("{error:#}"), "call-graph resolution failed");
                }
                if let Some(embedding) = project.embedding()
                    && let Err(error) = indexer::refresh_embeddings(&project.store, embedding).await
                {
                    tracing::error!(error = %format_args!("{error:#}"), "semantic embedding refresh failed");
                }
            });
        }

        tracing::info!(
            project = %spec.project_path,
            db = %spec.db_path.display(),
            watch = spec.watch,
            semantic_search = !spec.no_semantic_search,
            "shared project opened"
        );
        Ok(project)
    }

    fn embedding(&self, spec: &ProjectSpec) -> Result<Arc<SharedEmbedding>> {
        let mut models = self.models.lock().expect("model registry mutex poisoned");
        if let Some(shared) = models.get(&spec.embedding_model).and_then(Weak::upgrade) {
            if !shared.compatible(
                &spec.embedding_cache_dir,
                spec.embedding_model,
                spec.embedding_max_batch_size,
            ) {
                bail!(
                    "embedding model '{}' already loaded with different cache or batch settings",
                    spec.embedding_model
                );
            }
            return Ok(shared);
        }

        let shared = Arc::new(SharedEmbedding {
            service: EmbeddingService::new(
                spec.embedding_model,
                spec.embedding_cache_dir.clone(),
                spec.embedding_max_batch_size,
            ),
            cache_dir: spec.embedding_cache_dir.clone(),
        });
        models.insert(spec.embedding_model, Arc::downgrade(&shared));
        Ok(shared)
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
                Ok(Ok(ConnectAttempt::Rejected(error))) => {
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

async fn serve_connection(mut stream: UnixStream, registry: Arc<Registry>) -> Result<()> {
    validate_peer(&stream)?;
    let handshake: HandshakeEnvelope = read_frame(&mut stream).await?;
    if handshake.protocol != WORKER_PROTOCOL {
        write_frame(
            &mut stream,
            &HandshakeResponse {
                error: Some(format!(
                    "protocol mismatch: worker {WORKER_PROTOCOL}, client {}",
                    handshake.protocol
                )),
            },
        )
        .await?;
        return Ok(());
    }

    let project_spec: ProjectSpec = serde_json::from_value(handshake.project)?;
    let no_semantic_search = project_spec.no_semantic_search;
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
            return Ok(());
        }
    };
    write_frame(&mut stream, &HandshakeResponse { error: None }).await?;

    let service = GraphServer::new(project, no_semantic_search)
        .serve(stream)
        .await?;
    let result = service.waiting().await;
    tracing::debug!(?result, "shared worker session stopped");
    Ok(())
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
    async fn previous_protocol_without_batch_field_gets_mismatch_response() {
        let project = tempdir().unwrap();
        let db_dir = tempdir().unwrap();
        let mut request = serde_json::to_value(Handshake {
            protocol: WORKER_PROTOCOL - 1,
            project: spec(project.path(), db_dir.path()),
        })
        .unwrap();
        request["project"]
            .as_object_mut()
            .unwrap()
            .remove("embedding_max_batch_size");
        let (mut client, server) = UnixStream::pair().unwrap();
        let registry = Arc::new(Registry::default());
        let serving = tokio::spawn(serve_connection(server, registry));

        write_frame(&mut client, &request).await.unwrap();
        let response: HandshakeResponse = read_frame(&mut client).await.unwrap();
        let expected = format!(
            "protocol mismatch: worker {WORKER_PROTOCOL}, client {}",
            WORKER_PROTOCOL - 1
        );

        assert_eq!(response.error.as_deref(), Some(expected.as_str()));
        serving.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn handshake_rejection_preserves_error_chain() {
        let project = tempdir().unwrap();
        let db_dir = tempdir().unwrap();
        let project_spec = spec(project.path(), db_dir.path());
        drop(
            GraphStore::open(&project_spec.db_path, "other-model", 2)
                .await
                .unwrap(),
        );
        let (mut client, server) = UnixStream::pair().unwrap();
        let registry = Arc::new(Registry::default());
        let serving = tokio::spawn(serve_connection(server, registry));

        write_frame(
            &mut client,
            &Handshake {
                protocol: WORKER_PROTOCOL,
                project: project_spec,
            },
        )
        .await
        .unwrap();
        let response: HandshakeResponse = read_frame(&mut client).await.unwrap();
        let error = response.error.expect("expected project rejection");

        assert!(error.contains("opening graph store"), "{error}");
        assert!(error.contains("embedding model mismatch"), "{error}");
        assert!(error.contains("other-model"), "{error}");
        serving.await.unwrap().unwrap();
    }

    #[test]
    fn project_spec_rejects_zero_embedding_batch_size() {
        let project = tempdir().unwrap();
        let db_dir = tempdir().unwrap();
        let mut value = serde_json::to_value(spec(project.path(), db_dir.path())).unwrap();
        assert_eq!(value["embedding_max_batch_size"], 128);
        value["embedding_max_batch_size"] = serde_json::json!(0);
        assert!(serde_json::from_value::<ProjectSpec>(value).is_err());
    }

    #[tokio::test]
    async fn registry_reuses_project_handle() {
        let project = tempdir().unwrap();
        let db_dir = tempdir().unwrap();
        let spec = spec(project.path(), db_dir.path());
        let registry = Registry::default();
        let first = registry.project(&spec).await.unwrap();
        let second = registry.project(&spec).await.unwrap();
        assert!(Arc::ptr_eq(&first, &second));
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

    #[test]
    fn registry_shares_each_embedding_model_once() {
        let project = tempdir().unwrap();
        let db_dir = tempdir().unwrap();
        let jina = spec(project.path(), db_dir.path());
        let mut m3 = jina.clone();
        m3.embedding_model = EmbeddingModel::M3;
        let registry = Registry::default();

        let first = registry.embedding(&jina).unwrap();
        let second = registry.embedding(&jina).unwrap();
        let other = registry.embedding(&m3).unwrap();

        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &other));
    }

    fn spec(project: &Path, db_dir: &Path) -> ProjectSpec {
        ProjectSpec {
            project_path: project.to_string_lossy().into_owned(),
            db_path: db_dir.join("project.db"),
            scan_on_start: false,
            watch: false,
            no_semantic_search: true,
            embedding_model: EmbeddingModel::JinaCode,
            embedding_max_batch_size: NonZeroUsize::new(128).unwrap(),
            embedding_cache_dir: db_dir.join("cache"),
        }
    }
}
