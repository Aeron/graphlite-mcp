use std::{
    path::Path,
    sync::Arc,
    time::SystemTime,
};

use anyhow::Result;
use walkdir::WalkDir;

use crate::{db::GraphStore, parser};

/// Scans all supported source files under `root` and (re-)indexes those whose
/// mtime differs from the stored value.
///
/// Files inside ignored directories (target, node_modules, etc.) are skipped.
/// Index failures for individual files are logged as warnings rather than
/// aborting the scan.
pub async fn scan_project(root: &Path, store: &Arc<GraphStore>) -> Result<()> {
    tracing::info!(root = %root.display(), "starting project scan");
    let mut indexed = 0usize;
    let mut skipped = 0usize;

    for entry in WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| !is_ignored(e))
    {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(error = %e, "walkdir error; skipping entry");
                continue;
            }
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let Some(lang) = parser::language_from_path(path) else {
            continue;
        };
        let rel = match path.strip_prefix(root) {
            Ok(r) => r.to_string_lossy().into_owned(),
            Err(_) => continue,
        };
        // Normalizing path separators to forward slashes for cross-platform DB keys
        let rel = rel.replace('\\', "/");
        let mtime = match file_mtime(path) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(file = %rel, error = %e, "mtime read failed; skipping");
                continue;
            }
        };

        // Checking if the stored mtime matches; skip if unchanged
        match store.file_mtime(&rel).await {
            Ok(Some(stored)) if stored == mtime => {
                skipped += 1;
                continue;
            }
            Err(e) => {
                tracing::warn!(file = %rel, error = %e, "mtime query failed; re-indexing");
            }
            _ => {}
        }

        match index_one(path, &rel, lang, mtime, store).await {
            Ok((nodes, edges)) => {
                tracing::debug!(file = %rel, nodes, edges, "indexed");
                indexed += 1;
            }
            Err(e) => {
                tracing::warn!(file = %rel, error = %e, "index failed");
            }
        }
    }

    tracing::info!(indexed, skipped, "project scan complete");
    Ok(())
}

/// Parses and indexes a single source file.
///
/// Returns (node_count, edge_count) on success.
pub async fn index_one(
    path: &Path,
    rel: &str,
    lang: crate::db::Language,
    mtime: i64,
    store: &Arc<GraphStore>,
) -> Result<(usize, usize)> {
    let source = std::fs::read_to_string(path)?;
    let result = parser::parse_file(&source, rel, lang);
    let node_count = result.nodes.len();
    let edge_count = result.edges.len();
    store.index_file(rel, lang, mtime, result).await?;
    Ok((node_count, edge_count))
}

/// Returns the file's mtime as Unix seconds.
pub fn file_mtime(path: &Path) -> Result<i64> {
    let meta = std::fs::metadata(path)?;
    let mtime = meta
        .modified()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    Ok(mtime)
}

/// Returns true when a directory entry should be skipped entirely.
fn is_ignored(entry: &walkdir::DirEntry) -> bool {
    let name = entry.file_name().to_str().unwrap_or("");
    if entry.file_type().is_dir() {
        // Skipping well-known non-code and build artifact directories
        matches!(
            name,
            "target"
                | "node_modules"
                | ".git"
                | "__pycache__"
                | "vendor"
                | ".idea"
                | ".vscode"
                | "dist"
                | "build"
                | ".tox"
                | "venv"
                | ".venv"
                | ".mypy_cache"
                | ".pytest_cache"
                | "coverage"
        ) || name.starts_with('.')
    } else {
        false
    }
}

/// Converts an absolute path to a project-relative key, normalizing separators.
pub fn to_rel(absolute: &Path, root: &Path) -> Option<String> {
    absolute
        .strip_prefix(root)
        .ok()
        .map(|r| r.to_string_lossy().replace('\\', "/"))
}
