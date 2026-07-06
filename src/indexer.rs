use std::{
    collections::HashSet,
    fs::Metadata,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use anyhow::Result;
use tokio::task::JoinSet;
use walkdir::WalkDir;

use crate::{
    db::{GraphStore, Language},
    parser,
};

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
    let mut tasks = JoinSet::new();
    let max_in_flight = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);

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
        let Some(rel) = to_rel(path, root) else {
            continue;
        };
        let mtime = match entry_mtime(&entry) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(file = %rel, error = %e, "mtime read failed; skipping");
                continue;
            }
        };

        spawn_index_task(
            &mut tasks,
            path.to_path_buf(),
            rel,
            lang,
            mtime,
            Arc::clone(store),
        );
        if tasks.len() >= max_in_flight {
            collect_scan_task(&mut tasks, &mut indexed, &mut skipped).await;
        }
    }

    while !tasks.is_empty() {
        collect_scan_task(&mut tasks, &mut indexed, &mut skipped).await;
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
    lang: Language,
    mtime: i64,
    store: &Arc<GraphStore>,
) -> Result<(usize, usize)> {
    let path = path.to_path_buf();
    let rel_owned = rel.to_owned();
    let (result, node_count, edge_count) = tokio::task::spawn_blocking(move || {
        let source = std::fs::read_to_string(path)?;
        let result = parser::parse_file(&source, &rel_owned, lang);
        let node_count = result.nodes.len();
        let edge_count = result.edges.len();
        Ok::<_, anyhow::Error>((result, node_count, edge_count))
    })
    .await??;
    store.index_file(rel, lang, mtime, result).await?;
    Ok((node_count, edge_count))
}

/// Returns the file's mtime as Unix seconds.
pub fn file_mtime(path: &Path) -> Result<i64> {
    metadata_mtime(std::fs::metadata(path)?)
}

fn entry_mtime(entry: &walkdir::DirEntry) -> Result<i64> {
    metadata_mtime(entry.metadata()?)
}

fn metadata_mtime(meta: Metadata) -> Result<i64> {
    let mtime = meta
        .modified()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    Ok(mtime)
}

enum ScanOutcome {
    Indexed {
        rel: String,
        nodes: usize,
        edges: usize,
    },
    Skipped,
    Failed {
        rel: String,
        error: anyhow::Error,
    },
}

fn spawn_index_task(
    tasks: &mut JoinSet<ScanOutcome>,
    path: PathBuf,
    rel: String,
    lang: Language,
    mtime: i64,
    store: Arc<GraphStore>,
) {
    tasks.spawn(async move {
        match store.file_mtime(&rel).await {
            Ok(Some(stored)) if stored == mtime => return ScanOutcome::Skipped,
            Err(e) => {
                tracing::warn!(file = %rel, error = %e, "mtime query failed; re-indexing");
            }
            _ => {}
        }

        match index_one(&path, &rel, lang, mtime, &store).await {
            Ok((nodes, edges)) => ScanOutcome::Indexed { rel, nodes, edges },
            Err(error) => ScanOutcome::Failed { rel, error },
        }
    });
}

async fn collect_scan_task(
    tasks: &mut JoinSet<ScanOutcome>,
    indexed: &mut usize,
    skipped: &mut usize,
) {
    let Some(joined) = tasks.join_next().await else {
        return;
    };
    match joined {
        Ok(ScanOutcome::Indexed { rel, nodes, edges }) => {
            tracing::debug!(file = %rel, nodes, edges, "indexed");
            *indexed += 1;
        }
        Ok(ScanOutcome::Skipped) => {
            *skipped += 1;
        }
        Ok(ScanOutcome::Failed { rel, error }) => {
            tracing::warn!(file = %rel, error = %error, "index failed");
        }
        Err(e) => {
            tracing::warn!(error = %e, "index task failed");
        }
    }
}

/// Returns true when a directory entry should be skipped entirely.
fn is_ignored(entry: &walkdir::DirEntry) -> bool {
    entry.file_type().is_dir() && is_ignored_dir_name(entry.file_name().to_str().unwrap_or(""))
}

/// Returns true for well-known non-code, dependency, and build artifact
/// directory names (plus any dotfile directory).
fn is_ignored_dir_name(name: &str) -> bool {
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
}

/// Returns true when a project-relative path lies inside an ignored directory.
///
/// The initial scan prunes ignored directory trees up front via walkdir, but
/// the file watcher receives raw notify events and must reject paths under
/// ignored directories (vendor, target, .git, etc.) itself. Only directory
/// components gate the decision; the trailing filename is not checked.
pub fn is_ignored_rel(rel: &str) -> bool {
    match rel.rsplit_once('/') {
        Some((dirs, _file)) => dirs.split('/').any(is_ignored_dir_name),
        None => false,
    }
}

/// Removes indexed files whose paths now fall under an ignored directory.
///
/// Earlier versions (or a watcher without ignore filtering) could index files
/// under vendor/, target/, etc. This deletes those stale rows. Returns the
/// number of files removed.
pub async fn prune_ignored(store: &Arc<GraphStore>) -> Result<usize> {
    let files = store.all_indexed_files().await?;
    let mut removed = 0usize;
    for (rel, _lang) in &files {
        if is_ignored_rel(rel) {
            store.delete_file(rel).await?;
            removed += 1;
        }
    }
    tracing::info!(removed, "pruned indexed files under ignored directories");
    Ok(removed)
}

/// Resolves call-graph edges across all indexed files.
///
/// Reads all indexed files from the store, re-parses each for call sites,
/// resolves raw callee names against the project name index, and stores
/// `calls` edges with `inferred` confidence. Clears all previous `calls`
/// edges first so repeated calls are idempotent.
///
/// `root` must be the project root (not a sub-directory), because relative
/// paths from the store are joined against it to read source files.
pub async fn resolve_call_graph(root: &Path, store: &Arc<GraphStore>) -> Result<()> {
    tracing::info!(root = %root.display(), "resolving call graph");

    let name_idx = store.name_index().await?;
    if name_idx.is_empty() {
        tracing::debug!("name index empty; skipping call-graph resolution");
        return Ok(());
    }

    store.delete_calls_edges().await?;

    let files = store.all_indexed_files().await?;
    let mut total_resolved = 0usize;
    let mut total_skipped = 0usize;

    for (rel_path, lang) in &files {
        let abs_path = root.join(rel_path);
        let source = match std::fs::read_to_string(&abs_path) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(file = %rel_path, error = %e, "read failed; skipping call resolution");
                continue;
            }
        };

        let call_sites = parser::extract_call_sites(&source, rel_path, *lang);
        if call_sites.is_empty() {
            continue;
        }

        let fqn_ids = store.file_fqn_ids(rel_path).await?;
        let mut edges: HashSet<(i64, String)> = HashSet::new();

        for (caller_fqn, raw_callee) in &call_sites {
            let Some(&from_id) = fqn_ids.get(caller_fqn.as_str()) else {
                total_skipped += 1;
                continue;
            };
            match resolve_raw_callee(raw_callee, caller_fqn, &name_idx) {
                Some(target_fqn) => {
                    edges.insert((from_id, target_fqn));
                }
                None => {
                    total_skipped += 1;
                }
            }
        }

        if !edges.is_empty() {
            let batch: Vec<(i64, String)> = edges.into_iter().collect();
            total_resolved += store.insert_calls_edges(&batch).await?;
        }
    }

    tracing::info!(
        resolved = total_resolved,
        skipped = total_skipped,
        "call-graph resolution complete"
    );
    Ok(())
}

/// Resolves a raw callee text to a single project FQN, or returns None when
/// the call is external or ambiguous.
///
/// Resolution strategy:
/// 1. Extract the short name (last segment after "::" or ".").
/// 2. If exactly one project symbol has that name: return it (Inferred).
/// 3. If multiple: try container-hint narrowing for scoped calls (e.g.
///    "Type::method" -> filter candidates containing "::Type::method").
/// 4. Fall back to same-file preference: prefer a candidate in the caller's
///    file if it is the only one.
/// 5. Else: ambiguous, return None (not stored).
fn resolve_raw_callee(
    raw: &str,
    caller_fqn: &str,
    name_idx: &std::collections::HashMap<String, Vec<String>>,
) -> Option<String> {
    let short = callee_short_name(raw);
    if short.is_empty() {
        return None;
    }

    let candidates = name_idx.get(short)?;
    if candidates.is_empty() {
        return None;
    }

    if candidates.len() == 1 {
        return Some(candidates[0].clone());
    }

    // Container hint: "Type::method" -> filter candidates where FQN contains "::Type::method"
    if raw.contains("::") {
        let segs: Vec<&str> = raw.split("::").collect();
        if segs.len() >= 2 {
            let container = segs[segs.len() - 2];
            let suffix = format!("::{container}::{short}");
            let hit: Vec<_> = candidates
                .iter()
                .filter(|fqn| fqn.contains(&suffix))
                .collect();
            if hit.len() == 1 {
                return Some(hit[0].clone());
            }
        }
    }

    // Same-file preference: pick the unique candidate that lives in the caller's file
    if let Some(sep) = caller_fqn.find("::") {
        let file_prefix = &caller_fqn[..sep];
        let same_file: Vec<_> = candidates
            .iter()
            .filter(|fqn| {
                fqn.len() > file_prefix.len()
                    && fqn.starts_with(file_prefix)
                    && fqn[file_prefix.len()..].starts_with("::")
            })
            .collect();
        if same_file.len() == 1 {
            return Some(same_file[0].clone());
        }
    }

    None
}

/// Extracts the short name (last path segment) from a raw callee expression.
fn callee_short_name(raw: &str) -> &str {
    if let Some(pos) = raw.rfind("::") {
        &raw[pos + 2..]
    } else if let Some(pos) = raw.rfind('.') {
        &raw[pos + 1..]
    } else {
        raw
    }
}

/// Converts an absolute path to a project-relative key, normalizing separators.
pub fn to_rel(absolute: &Path, root: &Path) -> Option<String> {
    absolute
        .strip_prefix(root)
        .ok()
        .map(|r| r.to_string_lossy().replace('\\', "/"))
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{HashMap, HashSet},
        sync::Arc,
    };

    use super::{file_mtime, is_ignored_rel, prune_ignored, resolve_raw_callee, scan_project};
    use crate::db::{GraphStore, Language, ParseResult};

    #[test]
    fn ufcs_call_disambiguates_trait_qualified_methods() {
        // Two same-named methods on one type, distinguished only by trait
        let mut name_idx: HashMap<String, Vec<String>> = HashMap::new();
        name_idx.insert(
            "fmt".to_owned(),
            vec![
                "src/lib.rs::Foo::Display::fmt".to_owned(),
                "src/lib.rs::Foo::Debug::fmt".to_owned(),
            ],
        );
        // Bare `foo.fmt()` (raw "fmt") stays ambiguous -> None, not a wrong guess
        assert_eq!(
            resolve_raw_callee("fmt", "src/lib.rs::bar", &name_idx),
            None
        );
        // UFCS `Display::fmt` narrows via the container hint
        assert_eq!(
            resolve_raw_callee("Display::fmt", "src/lib.rs::bar", &name_idx),
            Some("src/lib.rs::Foo::Display::fmt".to_owned())
        );
    }

    #[tokio::test]
    async fn scan_project_indexes_supported_files() {
        let workspace = tempfile::TempDir::new().unwrap();
        let project = workspace.path().join("project");
        let db_dir = tempfile::TempDir::new().unwrap();
        let src_dir = project.join("src");
        let target_dir = project.join("target");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&target_dir).unwrap();
        let main_path = src_dir.join("main.rs");
        std::fs::write(&main_path, "fn main() {}\n").unwrap();
        std::fs::write(target_dir.join("generated.rs"), "fn generated() {}\n").unwrap();

        let store = Arc::new(GraphStore::open(&db_dir.path().join("t.db")).await.unwrap());
        scan_project(&project, &store).await.unwrap();

        let files: HashSet<_> = store
            .all_indexed_files()
            .await
            .unwrap()
            .into_iter()
            .map(|(path, _lang)| path)
            .collect();
        assert_eq!(files, HashSet::from(["src/main.rs".to_owned()]));
        assert_eq!(
            store.file_mtime("src/main.rs").await.unwrap(),
            Some(file_mtime(&main_path).unwrap())
        );
    }

    #[tokio::test]
    async fn prune_ignored_removes_only_ignored_paths() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(GraphStore::open(&dir.path().join("t.db")).await.unwrap());
        let empty = || ParseResult {
            nodes: vec![],
            edges: vec![],
        };
        store
            .index_file("vendor/x/y.go", Language::Go, 1, empty())
            .await
            .unwrap();
        store
            .index_file("src/main.rs", Language::Rust, 1, empty())
            .await
            .unwrap();

        let removed = prune_ignored(&store).await.unwrap();
        assert_eq!(removed, 1);

        let left = store.all_indexed_files().await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].0, "src/main.rs");
    }

    #[test]
    fn is_ignored_rel_skips_vendored_and_build_dirs() {
        assert!(is_ignored_rel("vendor/github.com/aws/smithy-go/x.go"));
        assert!(is_ignored_rel("target/debug/build/x.rs"));
        assert!(is_ignored_rel("a/b/.git/hooks/x.go"));
        assert!(is_ignored_rel("pkg/node_modules/lib/x.js"));
    }

    #[test]
    fn is_ignored_rel_allows_normal_sources() {
        assert!(!is_ignored_rel(
            "internal/controllers/applicants/controller.go"
        ));
        assert!(!is_ignored_rel("src/db/store.rs"));
        assert!(!is_ignored_rel("main.go"));
    }
}
