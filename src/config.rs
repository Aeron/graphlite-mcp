use std::{fs::OpenOptions, path::PathBuf, sync::Mutex};

use anyhow::{Result, anyhow};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use strum::Display;
use tracing_subscriber::{EnvFilter, fmt};

/// Local-only MCP server for code graph indexing and traversal.
#[derive(Args)]
pub struct Config {
    /// Project root directory to index. Defaults to the first workspace root
    /// reported by the MCP client, or the current working directory.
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
    /// Disable with --no-scan-on-start when the graph is already current.
    #[arg(
        long = "scan-on-start",
        env = "GRAPHLITE_SCAN_ON_START",
        default_value_t = true,
        value_parser = clap::builder::BoolishValueParser::new(),
        global = true
    )]
    pub scan_on_start: bool,

    /// Watches for file changes and re-indexes affected files automatically.
    /// Disable with --no-watch to run in on-demand-only mode.
    #[arg(
        long = "watch",
        env = "GRAPHLITE_WATCH",
        default_value_t = true,
        value_parser = clap::builder::BoolishValueParser::new(),
        global = true
    )]
    pub watch: bool,

    /// Disables semantic embeddings and semantic search.
    #[arg(
        long = "no-semantic-search",
        env = "GRAPHLITE_NO_SEMANTIC_SEARCH",
        action = clap::ArgAction::SetTrue,
        global = true
    )]
    pub no_semantic_search: bool,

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
        default_value_t = 128,
        value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..),
        global = true
    )]
    pub embedding_max_batch_size: usize,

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
        std::fs::create_dir_all(&path)?;
        Ok(std::fs::canonicalize(path)?)
    }

    /// Returns the DB file path for the given project path.
    pub fn db_path_for(&self, project_path: &str) -> PathBuf {
        let hash = Sha256::digest(project_path.as_bytes());
        self.db_dir().join(format!("{hash:x}.db"))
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
        let path = path.to_string_lossy().into_owned();

        if !self.allow_root && path == "/" {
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
    String::from_utf8(decoded).ok()
}

fn absolute_path(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

fn is_home_path(path: &str) -> bool {
    dirs::home_dir()
        .and_then(|h| h.to_str().map(|s| s == path))
        .unwrap_or(false)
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
            watch: true,
            no_semantic_search: false,
            embedding_model: EmbeddingModel::JinaCode,
            embedding_max_batch_size: 128,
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
            watch: true,
            no_semantic_search: false,
            embedding_model: EmbeddingModel::JinaCode,
            embedding_max_batch_size: 128,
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
    fn db_path_has_64_hex_chars_and_db_extension() {
        let path = config("/project").db_path_for("/project");
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(name.ends_with(".db"));
        let stem = &name[..name.len() - 3];
        assert_eq!(stem.len(), 64);
        assert!(stem.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn db_path_is_deterministic() {
        let a = config("/my/project").db_path_for("/my/project");
        let b = config("/my/project").db_path_for("/my/project");
        assert_eq!(a, b);
    }

    #[test]
    fn db_path_differs_per_project() {
        let a = config("/project/a").db_path_for("/project/a");
        let b = config("/project/b").db_path_for("/project/b");
        assert_ne!(a.file_name(), b.file_name());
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
        let uris = vec![
            "file://remote.example.com/project".into(),
            "file:///bad%GG".into(),
            "file:///project".into(),
        ];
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
