use std::{
    fs::{DirBuilder, OpenOptions},
    num::NonZeroUsize,
    os::unix::fs::DirBuilderExt,
    path::{Component, Path, PathBuf},
    sync::Mutex,
};

use anyhow::{Result, anyhow};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use strum::Display;
use tracing_subscriber::{EnvFilter, fmt};

/// Local-only MCP server for code graph indexing and traversal.
#[derive(Args)]
pub struct Config {
    /// Project root directory to index. Defaults to the first usable legacy MCP
    /// root, or the current working directory.
    #[arg(long = "project-path", env = "GRAPHLITE_PROJECT_PATH", global = true)]
    project_path: Option<String>,

    /// Directory for per-project DB files. Defaults to the XDG data home.
    #[arg(long = "db-dir", env = "GRAPHLITE_DB_DIR", global = true)]
    db_dir: Option<PathBuf>,

    /// Allows the filesystem root ("/") as the project path.
    #[arg(
        long = "allow-root",
        env = "GRAPHLITE_ALLOW_ROOT",
        default_value_t = false,
        value_parser = clap::builder::BoolishValueParser::new(),
        global = true
    )]
    allow_root: bool,

    /// Allows the home directory as the project path.
    #[arg(
        long = "allow-home",
        env = "GRAPHLITE_ALLOW_HOME",
        default_value_t = false,
        value_parser = clap::builder::BoolishValueParser::new(),
        global = true
    )]
    allow_home: bool,

    /// Scans the project for code files on server start.
    #[arg(
        long = "scan-on-start",
        env = "GRAPHLITE_SCAN_ON_START",
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        default_value_t = true,
        value_parser = clap::builder::BoolishValueParser::new(),
        global = true
    )]
    scan_on_start: bool,

    /// Skips the startup scan even when it is enabled elsewhere.
    #[arg(long, global = true)]
    no_scan_on_start: bool,

    /// Watches for file changes and re-indexes affected files automatically.
    #[arg(
        long = "watch",
        env = "GRAPHLITE_WATCH",
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        default_value_t = true,
        value_parser = clap::builder::BoolishValueParser::new(),
        global = true
    )]
    watch: bool,

    /// Disables file watching even when it is enabled elsewhere.
    #[arg(long, global = true)]
    no_watch: bool,

    /// Enables semantic embeddings and semantic search.
    #[arg(long, env = "GRAPHLITE_SEMANTIC_SEARCH", global = true)]
    semantic_search: bool,

    /// Disables semantic search even when it is enabled elsewhere.
    #[arg(long, env = "GRAPHLITE_NO_SEMANTIC_SEARCH", global = true)]
    no_semantic_search: bool,

    /// Local embedding model for code chunks.
    #[arg(
        long = "embedding-model",
        env = "GRAPHLITE_EMBEDDING_MODEL",
        default_value_t = EmbeddingModel::JinaCode,
        global = true
    )]
    pub embedding_model: EmbeddingModel,

    /// Maximum requested embedding inference batch size.
    #[arg(
        long = "embedding-max-batch-size",
        env = "GRAPHLITE_EMBEDDING_MAX_BATCH_SIZE",
        default_value = "128",
        global = true
    )]
    pub embedding_max_batch_size: NonZeroUsize,

    /// Directory for cached embedding model files.
    #[arg(
        long = "embedding-cache-dir",
        env = "GRAPHLITE_EMBEDDING_CACHE_DIR",
        global = true
    )]
    embedding_cache_dir: Option<PathBuf>,

    /// Write logs to this file instead of stderr.
    #[arg(long = "log-file", env = "GRAPHLITE_LOG_FILE", global = true)]
    pub log_file: Option<PathBuf>,

    /// Minimum log level when `RUST_LOG` is not set.
    #[arg(
        long = "log-level",
        env = "GRAPHLITE_LOG_LEVEL",
        default_value_t = LogLevel::Info,
        global = true
    )]
    log_level: LogLevel,
}

/// Selects minimum log verbosity.
#[derive(Debug, Clone, Copy, ValueEnum, Display)]
#[strum(serialize_all = "lowercase")]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

/// Selects a supported local embedding model.
#[derive(Debug, Clone, Copy, Deserialize, Eq, Hash, PartialEq, Serialize, ValueEnum)]
pub enum EmbeddingModel {
    /// jinaai/jina-embeddings-v2-base-code (768 dims; default)
    #[value(name = "jina-embeddings-v2-base-code")]
    JinaCode,
    /// BAAI/bge-small-en-v1.5 (384 dims, about 67 MB)
    #[value(name = "bge-small-en-v1.5")]
    Small,
    /// BAAI/bge-base-en-v1.5 (768 dims, about 210 MB)
    #[value(name = "bge-base-en-v1.5")]
    Base,
    /// BAAI/bge-large-en-v1.5 (1024 dims, about 620 MB)
    #[value(name = "bge-large-en-v1.5")]
    Large,
    /// BAAI/bge-m3 (1024 dims, about 2.3 GB; multilingual, 8192-token context)
    #[value(name = "bge-m3")]
    M3,
}

impl EmbeddingModel {
    /// Returns the conservative inference batch limit.
    pub(crate) const fn max_batch_size(self) -> usize {
        match self {
            EmbeddingModel::Small => 128,
            EmbeddingModel::Base => 64,
            EmbeddingModel::JinaCode | EmbeddingModel::Large => 32,
            EmbeddingModel::M3 => 8,
        }
    }
}

impl std::fmt::Display for EmbeddingModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.to_possible_value()
            .expect("all variants covered")
            .get_name()
            .fmt(f)
    }
}

impl From<EmbeddingModel> for fastembed::EmbeddingModel {
    fn from(model: EmbeddingModel) -> Self {
        match model {
            EmbeddingModel::JinaCode => fastembed::EmbeddingModel::JinaEmbeddingsV2BaseCode,
            EmbeddingModel::Small => fastembed::EmbeddingModel::BGESmallENV15,
            EmbeddingModel::Base => fastembed::EmbeddingModel::BGEBaseENV15,
            EmbeddingModel::Large => fastembed::EmbeddingModel::BGELargeENV15,
            EmbeddingModel::M3 => fastembed::EmbeddingModel::BGEM3,
        }
    }
}

impl Config {
    /// Reports whether to scan on startup.
    pub fn scan_on_start(&self) -> bool {
        self.scan_on_start && !self.no_scan_on_start
    }

    /// Reports whether to watch source files.
    pub fn watch(&self) -> bool {
        self.watch && !self.no_watch
    }

    /// Reports whether to generate embeddings and expose semantic search.
    pub fn semantic_search(&self) -> bool {
        self.semantic_search && !self.no_semantic_search
    }

    /// Returns the resolved embedding model cache directory.
    pub fn embedding_cache_dir(&self) -> PathBuf {
        let path = match &self.embedding_cache_dir {
            Some(path) => path.clone(),
            None => dirs::cache_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("graphlite-mcp"),
        };
        absolute_path(path)
    }

    /// Returns the raw CLI/env project path, if provided explicitly.
    pub fn explicit_project_path(&self) -> Option<&str> {
        self.project_path.as_deref()
    }

    /// Returns the absolute shared database directory.
    pub fn db_dir(&self) -> PathBuf {
        let path = self.db_dir.clone().unwrap_or_else(|| {
            dirs::data_local_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("graphlite-mcp")
        });
        let path = absolute_path(path);
        std::fs::canonicalize(&path).unwrap_or(path)
    }

    /// Creates and returns the canonical shared database directory.
    pub fn prepare_db_dir(&self) -> Result<PathBuf> {
        let path = self.db_dir();
        create_private_dir_all(&path)?;
        Ok(std::fs::canonicalize(path)?)
    }

    /// Returns a DB path with a basename slug and 16-character path hash.
    pub fn db_path_for(&self, project_path: &str) -> PathBuf {
        let digest = Sha256::digest(project_path.as_bytes());
        let hash = u64::from_be_bytes(
            digest[..8]
                .try_into()
                .expect("SHA-256 has at least 8 bytes"),
        );
        let basename = Path::new(project_path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("project");
        let mut slug = basename
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|part| !part.is_empty())
            .map(str::to_ascii_lowercase)
            .collect::<Vec<_>>()
            .join("-");

        // Limiting the ASCII slug to leave room for the hash and SQLite sidecar suffixes
        slug.truncate(80);
        let slug = slug.trim_end_matches('-');
        let slug = if slug.is_empty() { "project" } else { slug };
        self.db_dir().join(format!("{slug}-{hash:016x}.db"))
    }

    /// Resolves the effective project path from the explicit override or MCP roots.
    ///
    /// Priority: explicit arg > first local file:// root URI > CWD.
    pub fn resolve_project_path(&self, root_uris: &[String]) -> Result<String> {
        let path = if let Some(p) = self.project_path.as_deref() {
            p.to_owned()
        } else {
            root_uris
                .iter()
                .find_map(|uri| local_file_uri_path(uri))
                .or_else(|| {
                    std::env::current_dir()
                        .ok()
                        .and_then(|p| p.to_str().map(str::to_owned))
                })
                .ok_or_else(|| {
                    anyhow!(
                        "cannot determine project path: \
                         set --project-path or GRAPHLITE_PROJECT_PATH"
                    )
                })?
        };

        let path = std::path::absolute(path)?;
        // Resolving parent segments before validation to keep project identities stable
        let path = if path.components().any(|part| part == Component::ParentDir) {
            std::fs::canonicalize(&path).unwrap_or_else(|_| {
                let mut normalized = PathBuf::new();
                for component in path.components() {
                    if component == Component::ParentDir {
                        normalized.pop();
                    } else {
                        normalized.push(component);
                    }
                }
                normalized
            })
        } else {
            path
        };
        let path = path.to_string_lossy().into_owned();

        if !self.allow_root
            && (path == "/"
                || Path::new(&path)
                    .canonicalize()
                    .is_ok_and(|p| p == Path::new("/")))
        {
            return Err(anyhow!(
                "project path '/' is the filesystem root; \
                 use --allow-root to opt in, or set a real project directory \
                 via --project-path or GRAPHLITE_PROJECT_PATH"
            ));
        }
        if !self.allow_home && is_home_path(&path) {
            return Err(anyhow!(
                "project path is the home directory; \
                 use --allow-home to opt in, or set a specific project directory \
                 via --project-path or GRAPHLITE_PROJECT_PATH"
            ));
        }
        Ok(path)
    }

    /// Initialises the global tracing subscriber when a log destination is available.
    ///
    /// Writes to the configured file for every command. Otherwise writes to stderr only
    /// when `log_to_stderr` is true. Respects `RUST_LOG` when set; otherwise uses
    /// `--log-level` (default: info). Must be called once at startup.
    pub fn init_logging(&self, log_to_stderr: bool) -> Result<()> {
        if self.log_file.is_none() && !log_to_stderr {
            return Ok(());
        }

        let filter = EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new(self.log_level.to_string()));

        if let Some(log_path) = &self.log_file {
            if let Some(parent) = log_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_path)?;
            fmt()
                .with_env_filter(filter)
                .with_writer(Mutex::new(file))
                .with_ansi(false)
                .init();
        } else {
            fmt()
                .with_env_filter(filter)
                .with_writer(std::io::stderr)
                .init();
        }
        Ok(())
    }
}

fn local_file_uri_path(uri: &str) -> Option<String> {
    let path = uri.strip_prefix("file://")?;
    let path = path
        .get(..9)
        .filter(|host| host.eq_ignore_ascii_case("localhost"))
        .map_or(path, |_| &path[9..]);
    if !path.starts_with('/') || path.contains(['?', '#']) {
        return None;
    }

    // Decoding percent escapes as bytes to preserve UTF-8 file names
    let mut decoded = Vec::with_capacity(path.len());
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = (bytes.next()? as char).to_digit(16)? as u8;
            let low = (bytes.next()? as char).to_digit(16)? as u8;
            decoded.push((high << 4) | low);
        } else {
            decoded.push(byte);
        }
    }
    if decoded.contains(&0) {
        return None;
    }
    String::from_utf8(decoded).ok()
}

/// Creates missing directories with owner-only access, preserving existing modes.
pub(crate) fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

fn absolute_path(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

fn is_home_path(path: &str) -> bool {
    let Some(home) = dirs::home_dir() else {
        return false;
    };
    let candidate = Path::new(path);
    if candidate == home {
        return true;
    }
    match (candidate.canonicalize(), home.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(project_path: &str) -> Config {
        Config {
            project_path: Some(project_path.into()),
            db_dir: None,
            allow_root: false,
            allow_home: false,
            scan_on_start: true,
            no_scan_on_start: false,
            watch: true,
            no_watch: false,
            semantic_search: false,
            no_semantic_search: false,
            embedding_model: EmbeddingModel::JinaCode,
            embedding_max_batch_size: NonZeroUsize::new(128).unwrap(),
            embedding_cache_dir: None,
            log_file: None,
            log_level: LogLevel::Info,
        }
    }

    fn config_no_path() -> Config {
        Config {
            project_path: None,
            db_dir: None,
            allow_root: false,
            allow_home: false,
            scan_on_start: true,
            no_scan_on_start: false,
            watch: true,
            no_watch: false,
            semantic_search: false,
            no_semantic_search: false,
            embedding_model: EmbeddingModel::JinaCode,
            embedding_max_batch_size: NonZeroUsize::new(128).unwrap(),
            embedding_cache_dir: None,
            log_file: None,
            log_level: LogLevel::Info,
        }
    }

    #[test]
    fn embedding_models_have_conservative_batch_limits() {
        let cases = [
            (EmbeddingModel::Small, 128),
            (EmbeddingModel::Base, 64),
            (EmbeddingModel::JinaCode, 32),
            (EmbeddingModel::Large, 32),
            (EmbeddingModel::M3, 8),
        ];

        for (model, expected) in cases {
            assert_eq!(model.max_batch_size(), expected);
        }
    }

    #[test]
    fn jina_code_model_has_768_dimensions() {
        let model = fastembed::EmbeddingModel::from(EmbeddingModel::JinaCode);
        let info = fastembed::TextEmbedding::get_model_info(&model).unwrap();
        assert_eq!(info.dim, 768);
    }

    #[test]
    fn bge_m3_model_has_1024_dimensions() {
        let model = fastembed::EmbeddingModel::from(EmbeddingModel::M3);
        let info = fastembed::TextEmbedding::get_model_info(&model).unwrap();
        assert_eq!(info.dim, 1024);
    }

    #[test]
    fn db_path_matches_independent_sha256_example() {
        for (project, filename) in [
            ("/home/user/My Project", "my-project-78ce1d89993df547.db"),
            ("/work/project-10", "project-10-0dfd1cd0a1a3c92b.db"),
        ] {
            let c = config(project);
            assert_eq!(c.db_path_for(project), c.db_dir().join(filename));
        }
    }

    #[test]
    fn db_path_sanitizes_and_caps_basename() {
        let c = config_no_path();
        let cases = [
            (
                "/work/--My__Project...123--".to_owned(),
                "my-project-123".to_owned(),
            ),
            (
                "/work/Caf\u{e9}Team_\u{4e2d}\u{6587}_APP".to_owned(),
                "caf-team-app".to_owned(),
            ),
            ("/work/Project///".to_owned(), "project".to_owned()),
            ("/work/___".to_owned(), "project".to_owned()),
            ("/work/\u{4e2d}\u{6587}".to_owned(), "project".to_owned()),
            ("/".to_owned(), "project".to_owned()),
            (format!("/work/{}", "A".repeat(100)), "a".repeat(80)),
            (format!("/work/{}-Tail", "A".repeat(79)), "a".repeat(79)),
        ];

        for (project_path, expected_slug) in cases {
            let path = c.db_path_for(&project_path);
            let stem = path.file_stem().unwrap().to_str().unwrap();
            let (slug, hash) = stem.rsplit_once('-').unwrap();
            assert_eq!(slug, expected_slug, "{project_path:?}");
            assert_eq!(hash.len(), 16);
            assert!(
                hash.bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            );
            assert_eq!(path.extension().unwrap(), "db");
        }
    }

    #[test]
    fn db_path_is_deterministic() {
        let a = config("/my/project").db_path_for("/my/project");
        let b = config("/my/project").db_path_for("/my/project");
        assert_eq!(a, b);
    }

    #[test]
    fn db_path_hashes_full_path_when_slugs_match() {
        let c = config_no_path();
        let prefix = "a".repeat(80);
        let cases = [
            ("/one/project".to_owned(), "/two/project".to_owned()),
            ("/work/My.Project".to_owned(), "/work/my_project".to_owned()),
            (
                format!("/work/{prefix}first"),
                format!("/work/{prefix}second"),
            ),
        ];

        for (first, second) in cases {
            let a = c.db_path_for(&first);
            let b = c.db_path_for(&second);
            let a_stem = a.file_stem().unwrap().to_str().unwrap();
            let b_stem = b.file_stem().unwrap().to_str().unwrap();
            let (a_slug, a_hash) = a_stem.rsplit_once('-').unwrap();
            let (b_slug, b_hash) = b_stem.rsplit_once('-').unwrap();
            assert_eq!(a_slug, b_slug);
            assert_ne!(a_hash, b_hash);
        }
    }

    #[test]
    fn resolve_uses_explicit_path() {
        let c = config("/my/project");
        assert_eq!(
            c.resolve_project_path(&["file:///other".to_string()])
                .unwrap(),
            "/my/project"
        );
    }

    #[test]
    fn resolve_uses_first_root_uri() {
        let c = config_no_path();
        let uris = vec!["file:///first".to_string(), "file:///second".to_string()];
        assert_eq!(c.resolve_project_path(&uris).unwrap(), "/first");
    }

    #[test]
    fn resolve_decodes_file_root_uri() {
        let c = config_no_path();
        assert_eq!(
            c.resolve_project_path(&["file:///first%20project/caf%C3%A9%20%23%25".into()])
                .unwrap(),
            "/first project/café #%"
        );
    }

    #[test]
    fn resolve_accepts_localhost_file_root_uri() {
        let c = config_no_path();
        assert_eq!(
            c.resolve_project_path(&["file://LOCALHOST/first%20project".into()])
                .unwrap(),
            "/first project"
        );
    }

    #[test]
    fn resolve_skips_non_file_root_uri() {
        let c = config_no_path();
        let uris = vec![
            "https://example.com/project".into(),
            "file:///project".into(),
        ];
        assert_eq!(c.resolve_project_path(&uris).unwrap(), "/project");
    }

    #[test]
    fn resolve_skips_unusable_file_root_uris() {
        let c = config_no_path();
        let uris = [
            "",
            "https://example.com/project",
            "relative-project",
            "file://",
            "file://remote.example.com/project",
            "file://localhost",
            "file:///bad%",
            "file:///bad%GG",
            "file:///bad%FF",
            "file:///bad%00",
            "file:///project?query",
            "file:///project#fragment",
            "file:///project",
        ]
        .map(str::to_owned);
        assert_eq!(c.resolve_project_path(&uris).unwrap(), "/project");
    }

    #[test]
    fn resolve_falls_back_to_cwd_for_non_file_roots() {
        let c = config_no_path();
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            c.resolve_project_path(&["https://example.com/project".into()])
                .unwrap(),
            cwd.to_string_lossy()
        );
    }

    #[test]
    fn resolve_rejects_broad_path_aliases() {
        for path in ["/", "/..", "/../..", "/missing-project/../.."] {
            assert!(config(path).resolve_project_path(&[]).is_err(), "{path}");
        }
        let home = dirs::home_dir().unwrap();
        for path in [
            home.clone(),
            home.join("."),
            home.join("missing-project/.."),
        ] {
            assert!(
                config(path.to_str().unwrap())
                    .resolve_project_path(&[])
                    .is_err(),
                "{}",
                path.display()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_rejects_broad_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        for target in [PathBuf::from("/"), dirs::home_dir().unwrap()] {
            let link = tmp.path().join("broad");
            std::os::unix::fs::symlink(target, &link).unwrap();
            assert!(
                config(link.to_str().unwrap())
                    .resolve_project_path(&[])
                    .is_err()
            );
            std::fs::remove_file(link).unwrap();
        }
    }

    #[test]
    fn resolve_parent_aliases_share_database_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let direct = config(root.to_str().unwrap())
            .resolve_project_path(&[])
            .unwrap();
        let alias = config(root.join("missing-project/..").to_str().unwrap())
            .resolve_project_path(&[])
            .unwrap();
        assert_eq!(alias, direct);
        assert_eq!(
            config_no_path().db_path_for(&alias),
            config_no_path().db_path_for(&direct)
        );
        let mut c = config("/..");
        c.allow_root = true;
        assert_eq!(c.resolve_project_path(&[]).unwrap(), "/");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_preserves_existing_symlink_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let target = root.join("project");
        std::fs::create_dir(&target).unwrap();
        let link = root.join("alias");
        std::os::unix::fs::symlink(target, &link).unwrap();
        assert_eq!(
            config(link.to_str().unwrap())
                .resolve_project_path(&[])
                .unwrap(),
            link.to_str().unwrap()
        );
    }

    #[test]
    fn resolve_rejects_root_path() {
        assert_eq!(
            config("/")
                .resolve_project_path(&[])
                .unwrap_err()
                .to_string(),
            "project path '/' is the filesystem root; use --allow-root to opt in, or set a real project directory via --project-path or GRAPHLITE_PROJECT_PATH"
        );
    }

    #[test]
    fn resolve_allow_root_opts_in() {
        let mut c = config("/");
        c.allow_root = true;
        assert_eq!(c.resolve_project_path(&[]).unwrap(), "/");
    }
}
