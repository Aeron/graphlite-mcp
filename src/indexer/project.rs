use std::{
    collections::HashSet,
    fs::Metadata,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use anyhow::{Result, anyhow};
use ignore::{DirEntry, WalkBuilder};
use tokio::task::JoinSet;

use super::ignore::has_dot_dir_component;
use crate::{
    db::{GraphStore, Language},
    embedding::EmbeddingService,
    parser,
};

/// Scans all supported source files under `walk_root` and stores paths relative
/// to `project_root`.
///
/// Files ignored by nested `.gitignore` rules or dot directories are skipped.
/// Index failures for individual files are logged as warnings rather than
/// aborting the scan.
pub async fn scan_project(
    walk_root: &Path,
    project_root: &Path,
    store: &Arc<GraphStore>,
) -> Result<()> {
    tracing::info!(walk_root = %walk_root.display(), project_root = %project_root.display(), "starting project scan");
    let indexed_mtimes = store.indexed_file_mtimes().await?;
    let mut indexed = 0usize;
    let mut skipped = 0usize;
    let mut tasks = JoinSet::new();
    let mut seen = HashSet::new();
    let max_in_flight = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);

    let filter_root = project_root.to_path_buf();
    let mut walk = WalkBuilder::new(walk_root);
    walk.follow_links(false)
        .hidden(false)
        .parents(true)
        .ignore(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(false)
        .require_git(false)
        .filter_entry(move |e| {
            !has_dot_dir_component(
                &filter_root,
                e.path(),
                e.file_type().is_some_and(|file_type| file_type.is_dir()),
            )
        });

    for entry in walk.build() {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(error = %e, "walk error; skipping entry");
                continue;
            }
        };
        if !entry
            .file_type()
            .is_some_and(|file_type| file_type.is_file())
        {
            continue;
        }
        let path = entry.path();
        let Some(lang) = parser::language_from_path(path) else {
            continue;
        };
        let Some(rel) = to_rel(path, project_root) else {
            continue;
        };
        seen.insert(rel.clone());
        let mtime = match entry_mtime(&entry) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(file = %rel, error = %e, "mtime read failed; skipping");
                continue;
            }
        };

        if indexed_mtimes.get(&rel) == Some(&mtime) {
            skipped += 1;
            continue;
        }

        let path = path.to_path_buf();
        let store = Arc::clone(store);
        tasks.spawn(async move {
            let result = index_one(&path, &rel, lang, mtime, &store).await;
            (rel, result)
        });
        if tasks.len() >= max_in_flight {
            collect_scan_task(&mut tasks, &mut indexed).await;
        }
    }

    while !tasks.is_empty() {
        collect_scan_task(&mut tasks, &mut indexed).await;
    }

    // Removing indexed files no longer present in scan scope
    let scope_rel = to_rel(walk_root, project_root);
    let mut removed = 0usize;
    for rel in indexed_mtimes.keys() {
        if rel_in_scan_scope(rel, scope_rel.as_deref()) && !seen.contains(rel) {
            store.delete_file(rel).await?;
            removed += 1;
        }
    }

    tracing::info!(indexed, skipped, removed, "project scan complete");
    Ok(())
}

fn rel_in_scan_scope(rel: &str, scope_rel: Option<&str>) -> bool {
    scope_rel.is_some_and(|scope| Path::new(rel).starts_with(scope))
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

fn entry_mtime(entry: &DirEntry) -> Result<i64> {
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

async fn collect_scan_task(
    tasks: &mut JoinSet<(String, Result<(usize, usize)>)>,
    indexed: &mut usize,
) {
    let Some(joined) = tasks.join_next().await else {
        return;
    };
    match joined {
        Ok((rel, Ok((nodes, edges)))) => {
            tracing::debug!(file = %rel, nodes, edges, "indexed");
            *indexed += 1;
        }
        Ok((rel, Err(error))) => {
            tracing::warn!(file = %rel, error = %error, "index failed");
        }
        Err(e) => {
            tracing::warn!(error = %e, "index task failed");
        }
    }
}

/// Stores embeddings for indexed symbols without vectors.
pub async fn refresh_embeddings(
    store: &Arc<GraphStore>,
    embedding: &EmbeddingService,
) -> Result<usize> {
    const BATCH_SIZE: usize = 128;

    let pending = store.pending_embedding_inputs().await?;
    let mut stored = 0usize;
    for batch in pending.chunks(BATCH_SIZE) {
        let ids: Vec<i64> = batch.iter().map(|(node_id, _)| *node_id).collect();
        let texts: Vec<String> = batch.iter().map(|(_, text)| text.clone()).collect();
        let vectors = embedding.embed_batch_owned(texts).await?;
        stored += vectors.len();
        store
            .insert_embeddings(ids.into_iter().zip(vectors).collect())
            .await?;
    }
    tracing::info!(stored, "semantic embedding refresh complete");
    Ok(stored)
}

/// Resolves call-graph edges across all indexed files.
///
/// Reads all indexed files from the store, re-parses each for call sites,
/// resolves raw callee names against the project name index, and stores
/// `calls` edges. Output reports their derived confidence as `inferred`.
/// Clears previous `calls` edges first so repeated calls are idempotent.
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
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // The watcher can miss a whole-directory removal (it only
                // matches file paths with a known extension), leaving stale
                // rows behind; self-heal here since every file gets read anyway.
                tracing::info!(file = %rel_path, "indexed file no longer exists; removing stale entry");
                if let Err(e) = store.delete_file(rel_path).await {
                    tracing::warn!(file = %rel_path, error = %e, "failed to remove stale index entry");
                }
                continue;
            }
            Err(e) => {
                tracing::warn!(file = %rel_path, error = %e, "read failed; skipping call resolution");
                continue;
            }
        };

        let call_sites = parser::extract_call_sites(&source, rel_path, *lang);
        if call_sites.is_empty() {
            continue;
        }

        let Some(lang_name_idx) = name_idx.get(lang) else {
            continue;
        };
        let fqn_ids = store.file_fqn_ids(rel_path).await?;
        let mut edges: HashSet<(i64, String)> = HashSet::new();

        for (caller_fqn, raw_callee) in &call_sites {
            let Some(&from_id) = fqn_ids.get(caller_fqn.as_str()) else {
                total_skipped += 1;
                continue;
            };
            match resolve_raw_callee(raw_callee, caller_fqn, lang_name_idx) {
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

/// Resolves a supported path form to a path relative to the project root.
pub fn resolve_project_relative_path(path: &Path, project_root: &Path) -> Result<PathBuf> {
    let root = project_root.canonicalize().map_err(|error| {
        anyhow!(
            "failed to resolve project root {}: {error}",
            project_root.display()
        )
    })?;

    // Trying exact path before stripping an optional project root name
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        let direct = root.join(path);
        let has_root_prefix = root.file_name().is_some_and(|root_name| {
            matches!(path.components().next(), Some(Component::Normal(name)) if name == root_name)
        });
        if direct.exists() || !has_root_prefix {
            direct
        } else {
            root.join(path.components().skip(1).collect::<PathBuf>())
        }
    };

    let absolute = candidate.canonicalize().map_err(|_| {
        anyhow!(
            "path not found under project root: {} (root: {})",
            path.display(),
            root.display()
        )
    })?;
    let relative = absolute.strip_prefix(&root).map_err(|_| {
        anyhow!(
            "path is outside project root: {} (root: {})",
            path.display(),
            root.display()
        )
    })?;
    Ok(relative.to_path_buf())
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
        path::{Path, PathBuf},
        sync::Arc,
    };

    use super::{file_mtime, resolve_project_relative_path, resolve_raw_callee, scan_project};
    use crate::db::GraphStore;

    #[test]
    fn resolves_project_paths_without_crossing_into_siblings() {
        let workspace = tempfile::TempDir::new().unwrap();
        let project = workspace.path().join("project");
        let source = project.join("src/lib.rs");
        let nested_same_name = project.join("project/lib.rs");
        let sibling = workspace.path().join("sibling/src/lib.rs");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(nested_same_name.parent().unwrap()).unwrap();
        std::fs::create_dir_all(sibling.parent().unwrap()).unwrap();
        std::fs::write(&source, "fn source() {}\n").unwrap();
        std::fs::write(&nested_same_name, "fn nested() {}\n").unwrap();
        std::fs::write(&sibling, "fn sibling() {}\n").unwrap();

        assert_eq!(
            resolve_project_relative_path(Path::new("src/lib.rs"), &project).unwrap(),
            PathBuf::from("src/lib.rs")
        );
        assert_eq!(
            resolve_project_relative_path(Path::new("project/src/lib.rs"), &project).unwrap(),
            PathBuf::from("src/lib.rs")
        );
        assert_eq!(
            resolve_project_relative_path(&source, &project).unwrap(),
            PathBuf::from("src/lib.rs")
        );
        assert_eq!(
            resolve_project_relative_path(Path::new("project/lib.rs"), &project).unwrap(),
            PathBuf::from("project/lib.rs")
        );
        let missing = resolve_project_relative_path(Path::new("sibling/src/lib.rs"), &project)
            .unwrap_err()
            .to_string();
        assert!(missing.contains("path not found under project root"));
        assert!(resolve_project_relative_path(&sibling, &project).is_err());
    }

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
        let generated_dir = project.join("generated");
        let nested_generated_dir = src_dir.join("gen");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&generated_dir).unwrap();
        std::fs::create_dir_all(&nested_generated_dir).unwrap();
        let main_path = src_dir.join("main.rs");
        std::fs::write(project.join(".gitignore"), "generated/\n").unwrap();
        std::fs::write(src_dir.join(".gitignore"), "gen/\n").unwrap();
        std::fs::write(&main_path, "fn main() {}\n").unwrap();
        std::fs::write(generated_dir.join("generated.rs"), "fn generated() {}\n").unwrap();
        std::fs::write(nested_generated_dir.join("nested.rs"), "fn nested() {}\n").unwrap();

        let store = Arc::new(
            GraphStore::open(&db_dir.path().join("t.db"), "test-model", 2)
                .await
                .unwrap(),
        );
        scan_project(&project, &project, &store).await.unwrap();

        let files: HashSet<_> = store
            .all_indexed_files()
            .await
            .unwrap()
            .into_iter()
            .map(|(path, _lang)| path)
            .collect();
        assert_eq!(files, HashSet::from(["src/main.rs".to_owned()]));
        let mtimes = store.indexed_file_mtimes().await.unwrap();
        assert_eq!(
            mtimes.get("src/main.rs"),
            Some(&file_mtime(&main_path).unwrap())
        );
    }

    #[tokio::test]
    async fn scan_project_subdir_uses_project_relative_paths_and_parent_gitignore() {
        let workspace = tempfile::TempDir::new().unwrap();
        let project = workspace.path().join("project");
        let db_dir = tempfile::TempDir::new().unwrap();
        let src_dir = project.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(project.join(".gitignore"), "src/ignored.rs\n").unwrap();
        std::fs::write(src_dir.join("main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(src_dir.join("ignored.rs"), "fn ignored() {}\n").unwrap();

        let store = Arc::new(
            GraphStore::open(&db_dir.path().join("t.db"), "test-model", 2)
                .await
                .unwrap(),
        );
        scan_project(&src_dir, &project, &store).await.unwrap();

        let files: HashSet<_> = store
            .all_indexed_files()
            .await
            .unwrap()
            .into_iter()
            .map(|(path, _lang)| path)
            .collect();
        assert_eq!(files, HashSet::from(["src/main.rs".to_owned()]));
    }

    #[tokio::test]
    async fn scan_project_removes_deleted_files_in_scope() {
        let workspace = tempfile::TempDir::new().unwrap();
        let project = workspace.path().join("project");
        let db_dir = tempfile::TempDir::new().unwrap();
        let src_dir = project.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let main_path = src_dir.join("main.rs");
        std::fs::write(&main_path, "fn main() {}\n").unwrap();

        let store = Arc::new(
            GraphStore::open(&db_dir.path().join("t.db"), "test-model", 2)
                .await
                .unwrap(),
        );
        scan_project(&project, &project, &store).await.unwrap();
        std::fs::remove_file(main_path).unwrap();
        scan_project(&project, &project, &store).await.unwrap();

        assert!(store.all_indexed_files().await.unwrap().is_empty());
    }
}
