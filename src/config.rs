use std::{
    borrow::Cow,
    fs::OpenOptions,
    path::{Path, PathBuf},
    sync::Mutex,
};

use anyhow::Result;
use tracing_subscriber::{EnvFilter, fmt};

/// Error returned by [`Config::resolve_project_path`] when a valid path cannot be produced.
#[derive(Debug, PartialEq, Eq)]
pub enum ResolveError {
    /// No source (explicit arg, root URIs, or CWD) yielded a usable path.
    NotFound,
    /// The resolved path is the filesystem root; use `--allow-root` to opt in.
    RootPath,
    /// The resolved path is the home directory; use `--allow-home` to opt in.
    HomePath,
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(
                f,
                "cannot determine project path: \
                 set --project-path or GRAPHLITE_PROJECT_PATH"
            ),
            Self::RootPath => write!(
                f,
                "project path '/' is the filesystem root; \
                 use --allow-root to opt in, or set a real project directory \
                 via --project-path or GRAPHLITE_PROJECT_PATH"
            ),
            Self::HomePath => write!(
                f,
                "project path is the home directory; \
                 use --allow-home to opt in, or set a specific project directory \
                 via --project-path or GRAPHLITE_PROJECT_PATH"
            ),
        }
    }
}

use clap::Parser;
use sha2::{Digest, Sha256};

/// Local-only MCP server for code graph indexing and traversal.
#[derive(Parser)]
#[command(name = "graphlite-mcp", version)]
pub struct Config {
    /// Project root directory to index. Defaults to the first workspace root
    /// reported by the MCP client, or the current working directory.
    #[arg(long = "project-path", env = "GRAPHLITE_PROJECT_PATH")]
    project_path: Option<String>,

    /// Directory for per-project DB files. Defaults to the XDG data home.
    #[arg(long = "db-dir", env = "GRAPHLITE_DB_DIR")]
    db_dir: Option<PathBuf>,

    /// Allows the filesystem root ("/") as the project path.
    #[arg(
        long = "allow-root",
        env = "GRAPHLITE_ALLOW_ROOT",
        default_value_t = false,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    allow_root: bool,

    /// Allows the home directory as the project path.
    #[arg(
        long = "allow-home",
        env = "GRAPHLITE_ALLOW_HOME",
        default_value_t = false,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    allow_home: bool,

    /// Scans the project for code files on server start.
    /// Disable with --no-scan-on-start when the graph is already current.
    #[arg(
        long = "scan-on-start",
        env = "GRAPHLITE_SCAN_ON_START",
        default_value_t = true,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    pub scan_on_start: bool,

    /// Watches for file changes and re-indexes affected files automatically.
    /// Disable with --no-watch to run in on-demand-only mode.
    #[arg(
        long = "watch",
        env = "GRAPHLITE_WATCH",
        default_value_t = true,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    pub watch: bool,

    /// Write logs to this file instead of stderr.
    #[arg(long = "log-file", env = "GRAPHLITE_LOG_FILE")]
    pub log_file: Option<PathBuf>,

    /// Minimum log level when `RUST_LOG` is not set.
    #[arg(
        long = "log-level",
        env = "GRAPHLITE_LOG_LEVEL",
        default_value_t = LogLevel::Info
    )]
    log_level: LogLevel,
}

/// Minimum log verbosity level.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

impl std::fmt::Display for LogLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            LogLevel::Trace => "trace",
            LogLevel::Debug => "debug",
            LogLevel::Info => "info",
            LogLevel::Warn => "warn",
            LogLevel::Error => "error",
        })
    }
}

impl Config {
    /// Returns the resolved DB directory.
    pub fn db_dir(&self) -> Cow<'_, Path> {
        match &self.db_dir {
            Some(p) => Cow::Borrowed(p.as_path()),
            None => Cow::Owned(
                dirs::data_local_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join("graphlite-mcp"),
            ),
        }
    }

    /// Returns the raw CLI/env project path, if provided explicitly.
    pub fn explicit_project_path(&self) -> Option<&str> {
        self.project_path.as_deref()
    }

    /// Returns the DB file path for the given project path hash.
    pub fn db_path_for(&self, project_path: &str) -> PathBuf {
        self.db_dir()
            .join(format!("{}.db", Self::project_path_hash(project_path)))
    }

    /// Resolves the effective project path from the explicit override or MCP roots.
    ///
    /// Priority: explicit arg > first non-empty file:// root URI > CWD.
    pub fn resolve_project_path(&self, root_uris: &[String]) -> Result<String, ResolveError> {
        let path = if let Some(p) = self.project_path.as_deref() {
            p.to_owned()
        } else {
            root_uris
                .iter()
                .filter_map(|uri| {
                    let p = uri.strip_prefix("file://").unwrap_or(uri.as_str());
                    (!p.is_empty()).then_some(p.to_owned())
                })
                .next()
                .or_else(|| {
                    std::env::current_dir()
                        .ok()
                        .and_then(|p| p.to_str().map(str::to_owned))
                })
                .ok_or(ResolveError::NotFound)?
        };

        if !self.allow_root && is_root_path(&path) {
            return Err(ResolveError::RootPath);
        }
        if !self.allow_home && is_home_path(&path) {
            return Err(ResolveError::HomePath);
        }
        Ok(path)
    }

    /// Initialises the global tracing subscriber.
    ///
    /// Writes to the file when set, falling back to stderr. Respects `RUST_LOG` when
    /// set; otherwise uses `--log-level` (default: info). Must be called once at startup.
    pub fn init_logging(&self) -> Result<()> {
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

    /// Returns a SHA-256 hex digest of the given project path string.
    pub fn project_path_hash(project_path: &str) -> String {
        let hash = Sha256::digest(project_path.as_bytes());
        format!("{hash:x}")
    }
}

fn is_root_path(path: &str) -> bool {
    path == "/"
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
            log_file: None,
            log_level: LogLevel::Info,
        }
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
            c.resolve_project_path(&["file:///other".to_string()]),
            Ok("/my/project".to_owned())
        );
    }

    #[test]
    fn resolve_uses_first_root_uri() {
        let c = config_no_path();
        let uris = vec!["file:///first".to_string(), "file:///second".to_string()];
        assert_eq!(c.resolve_project_path(&uris), Ok("/first".to_owned()));
    }

    #[test]
    fn resolve_rejects_root_path() {
        assert_eq!(
            config("/").resolve_project_path(&[]),
            Err(ResolveError::RootPath)
        );
    }

    #[test]
    fn resolve_allow_root_opts_in() {
        let mut c = config("/");
        c.allow_root = true;
        assert_eq!(c.resolve_project_path(&[]), Ok("/".to_owned()));
    }
}
