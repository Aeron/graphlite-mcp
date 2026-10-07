use std::{
    collections::HashSet,
    fs::Metadata,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use anyhow::{Context, Result, anyhow};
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
/// aborting the scan. Retains unseen indexed files when traversal is incomplete.
/// Returns whether at least one file was indexed or removed.
pub async fn scan_project(
    walk_root: &Path,
    project_root: &Path,
    store: &Arc<GraphStore>,
) -> Result<bool> {
    tracing::info!(walk_root = %walk_root.display(), project_root = %project_root.display(), "starting project scan");
    let indexed_mtimes = store.indexed_file_mtimes().await?;
    let scan_root = walk_root.to_path_buf();
    let root = project_root.to_path_buf();

    // ponytail: Collecting metadata before bounded indexing; streaming if path memory becomes limiting
    let (files, skipped, unseen, walk_complete) = tokio::task::spawn_blocking(move || {
        let mut files = Vec::new();
        let mut seen = HashSet::new();
        let mut skipped = 0usize;
        let mut walk_complete = true;
        let filter_root = root.clone();
        let mut walk = WalkBuilder::new(&scan_root);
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
                    walk_complete = false;
                    tracing::warn!(error = %e, "walk error; skipping entry");
                    continue;
                }
            };
            if let Some(error) = entry.error() {
                walk_complete = false;
                tracing::warn!(file = %entry.path().display(), %error, "walk entry error; ignore rules may be incomplete");
            }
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
            let Some(rel) = to_rel(path, &root) else {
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
            files.push((path.to_path_buf(), rel, lang, mtime));
        }

        let scope_rel = to_rel(&scan_root, &root);
        let unseen: Vec<_> = indexed_mtimes
            .into_keys()
            .filter(|rel| rel_in_scan_scope(rel, scope_rel.as_deref()) && !seen.contains(rel))
            .collect();
        (files, skipped, unseen, walk_complete)
    })
    .await
    .context("project traversal task failed; unseen indexed files retained")?;

    let mut indexed = 0usize;
    let mut tasks = JoinSet::new();
    let max_in_flight = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    for (path, rel, lang, mtime) in files {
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

    // Removing unseen indexed files only after complete traversal
    let mut removed = 0usize;
    if walk_complete {
        for rel in unseen {
            store.delete_file(&rel).await?;
            removed += 1;
        }
    } else {
        tracing::warn!(walk_root = %walk_root.display(), "skipping index pruning because traversal was incomplete; unseen indexed files retained");
    }

    tracing::info!(
        indexed,
        skipped,
        removed,
        walk_complete,
        "project scan finished"
    );
    Ok(indexed > 0 || removed > 0)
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

/// Returns the file's mtime as Unix nanoseconds.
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
        .as_nanos()
        .try_into()?;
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
    let mut pending = store.pending_embedding_inputs().await?.into_iter();
    let mut stored = 0usize;
    while pending.len() > 0 {
        let (node_ids, texts): (Vec<_>, Vec<_>) =
            pending.by_ref().take(embedding.batch_size()).unzip();
        let vectors = embedding.embed_batch_owned(texts).await?;
        stored += vectors.len();
        store
            .insert_embeddings(node_ids.into_iter().zip(vectors).collect())
            .await?;
    }
    tracing::info!(stored, "semantic embedding refresh complete");
    Ok(stored)
}

/// Resolves call-graph edges from persisted call sites.
///
/// Resolves raw callee names against the project name index, then replaces all
/// `calls` edges atomically. Output reports their derived confidence as `inferred`.
pub async fn resolve_call_graph(store: &Arc<GraphStore>) -> Result<()> {
    tracing::info!("resolving call graph");

    let name_idx = store.name_index().await?;
    let call_sites = store.persisted_call_sites().await?;
    let mut edges: HashSet<(i64, String)> = HashSet::new();
    let mut total_skipped = 0usize;

    for (caller_id, caller_fqn, raw_callee, language) in call_sites {
        let Some(language_name_idx) = name_idx.get(&language) else {
            total_skipped += 1;
            continue;
        };
        match resolve_raw_callee(&raw_callee, &caller_fqn, language_name_idx) {
            Some(target_fqn) => {
                edges.insert((caller_id, target_fqn));
            }
            None => {
                total_skipped += 1;
            }
        }
    }

    let edges: Vec<(i64, String)> = edges.into_iter().collect();
    let total_resolved = store.replace_calls_edges(&edges).await?;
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
/// 2. For explicitly scoped Rust calls, match inline or file-backed module paths.
/// 3. Otherwise, use a unique same-name symbol when available.
/// 4. Fall back to a unique same-file candidate; reject ambiguous names.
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

    // Matching explicit Rust scopes before name uniqueness to avoid linking
    // external calls such as std::fs::read to a local function named read
    if let Some(path) = raw.strip_prefix("crate::") {
        let mut matches = candidates
            .iter()
            .filter(|fqn| rust_module_path(fqn).is_some_and(|candidate| candidate == path));
        let hit = matches.next()?;
        return matches.next().is_none().then(|| hit.clone());
    }
    if raw.contains("::") && !raw.starts_with("self::") && !raw.starts_with("super::") {
        let suffix = format!("::{raw}");
        let mut matches = candidates.iter().filter(|fqn| {
            fqn.ends_with(&suffix)
                || rust_module_path(fqn)
                    .is_some_and(|candidate| candidate == raw || candidate.ends_with(&suffix))
        });
        let hit = matches.next()?;
        return matches.next().is_none().then(|| hit.clone());
    }

    if candidates.len() == 1 {
        return Some(candidates[0].clone());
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

/// Builds a Rust module path from a file-backed or inline symbol FQN.
fn rust_module_path(fqn: &str) -> Option<String> {
    let (file, symbol) = fqn.split_once("::")?;
    let file = file
        .strip_prefix("src/")
        .unwrap_or(file)
        .strip_suffix(".rs")?;
    let file = file.strip_suffix("/mod").unwrap_or(file);
    let file = if file == "lib" || file == "main" {
        ""
    } else {
        file
    };
    let module = file.replace('/', "::");
    Some(if module.is_empty() {
        symbol.to_owned()
    } else {
        format!("{module}::{symbol}")
    })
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
        fs::{File, FileTimes},
        path::{Path, PathBuf},
        sync::Arc,
        time::{Duration, SystemTime},
    };

    use super::{
        file_mtime, resolve_call_graph, resolve_project_relative_path, resolve_raw_callee,
        scan_project,
    };
    use crate::db::{EdgeKind, GraphStore, Language, NodeKind, ParseResult, ParsedNode};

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

    #[test]
    fn sibling_module_call_resolves_across_files() {
        let name_idx = HashMap::from([(
            "run".to_owned(),
            vec![
                "src/lib.rs::Foo::run".to_owned(),
                "src/worker.rs::run".to_owned(),
            ],
        )]);
        assert_eq!(
            resolve_raw_callee("worker::run", "src/lib.rs::caller", &name_idx),
            Some("src/worker.rs::run".to_owned())
        );
    }

    #[test]
    fn crate_scoped_call_requires_matching_module_and_type() {
        let mut name_idx =
            HashMap::from([("run".to_owned(), vec!["src/lib.rs::Bar::run".to_owned()])]);
        assert_eq!(
            resolve_raw_callee("crate::foo::Foo::run", "src/lib.rs::caller", &name_idx),
            None
        );
        name_idx
            .get_mut("run")
            .unwrap()
            .push("src/foo.rs::Foo::run".to_owned());
        assert_eq!(
            resolve_raw_callee("crate::foo::Foo::run", "src/lib.rs::caller", &name_idx),
            Some("src/foo.rs::Foo::run".to_owned())
        );
        assert_eq!(
            resolve_raw_callee("foo::Foo::run", "src/lib.rs::caller", &name_idx),
            Some("src/foo.rs::Foo::run".to_owned())
        );
    }

    #[test]
    fn qualified_external_calls_do_not_resolve_to_unrelated_project_symbols() {
        let mut name_idx = HashMap::from([
            ("read".to_owned(), vec!["src/lib.rs::read".to_owned()]),
            ("run".to_owned(), vec!["src/lib.rs::Foo::run".to_owned()]),
        ]);
        assert_eq!(
            resolve_raw_callee("std::fs::read", "src/lib.rs::caller", &name_idx),
            None
        );
        name_idx
            .get_mut("read")
            .unwrap()
            .push("src/fs.rs::read".to_owned());
        assert_eq!(
            resolve_raw_callee("std::fs::read", "src/lib.rs::caller", &name_idx),
            None
        );
        assert_eq!(
            resolve_raw_callee("Foo::run", "src/lib.rs::caller", &name_idx),
            Some("src/lib.rs::Foo::run".to_owned())
        );
        assert_eq!(
            resolve_raw_callee("crate::read", "src/lib.rs::caller", &name_idx),
            Some("src/lib.rs::read".to_owned())
        );
    }

    #[tokio::test]
    async fn resolve_call_graph_uses_persisted_sites_without_source() {
        let db_dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(
            GraphStore::open(&db_dir.path().join("t.db"), "test-model", 2)
                .await
                .unwrap(),
        );
        let node = |name: &str, fqn: &str| ParsedNode {
            kind: NodeKind::Fn,
            name: name.into(),
            fqn: fqn.into(),
            line: 1,
            col: 0,
            content: format!("fn {name}() {{}}"),
        };
        store
            .index_file(
                "src/lib.rs",
                Language::Rust,
                1,
                ParseResult {
                    nodes: vec![
                        node("caller", "src/lib.rs::caller"),
                        node("target", "src/lib.rs::target"),
                    ],
                    edges: vec![],
                    call_sites: vec![("src/lib.rs::caller".into(), "target".into())],
                },
            )
            .await
            .unwrap();

        resolve_call_graph(&store).await.unwrap();

        let callees = store.callees("src/lib.rs::caller").await.unwrap();
        assert_eq!(
            callees,
            vec![("src/lib.rs::target".to_owned(), EdgeKind::Calls)]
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
        assert!(scan_project(&project, &project, &store).await.unwrap());
        assert!(!scan_project(&project, &project, &store).await.unwrap());

        let files: HashSet<_> = store
            .indexed_file_mtimes()
            .await
            .unwrap()
            .into_keys()
            .collect();
        assert_eq!(files, HashSet::from(["src/main.rs".to_owned()]));
        let mtimes = store.indexed_file_mtimes().await.unwrap();
        assert_eq!(
            mtimes.get("src/main.rs"),
            Some(&file_mtime(&main_path).unwrap())
        );
    }

    #[tokio::test]
    async fn scan_project_reindexes_same_second_edits() {
        let project = tempfile::TempDir::new().unwrap();
        let db_dir = tempfile::TempDir::new().unwrap();
        let source = project.path().join("lib.rs");
        let set_mtime = |nanos| {
            File::options()
                .write(true)
                .open(&source)
                .unwrap()
                .set_times(
                    FileTimes::new()
                        .set_modified(SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, nanos)),
                )
                .unwrap();
        };
        std::fs::write(&source, "fn before() {}\n").unwrap();
        set_mtime(100);
        let store = Arc::new(
            GraphStore::open(&db_dir.path().join("t.db"), "test-model", 2)
                .await
                .unwrap(),
        );
        assert!(
            scan_project(project.path(), project.path(), &store)
                .await
                .unwrap()
        );
        std::fs::write(&source, "fn after() {}\n").unwrap();
        set_mtime(200);
        assert!(
            scan_project(project.path(), project.path(), &store)
                .await
                .unwrap()
        );
        let symbols = store.file_symbols("lib.rs").await.unwrap();
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].fqn, "lib.rs::after");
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
            .indexed_file_mtimes()
            .await
            .unwrap()
            .into_keys()
            .collect();
        assert_eq!(files, HashSet::from(["src/main.rs".to_owned()]));
    }

    #[tokio::test]
    async fn scan_project_retains_indexed_files_after_walk_error() {
        let project = tempfile::TempDir::new().unwrap();
        let db_dir = tempfile::TempDir::new().unwrap();
        let src_dir = project.path().join("src");
        std::fs::create_dir(&src_dir).unwrap();
        std::fs::write(src_dir.join("main.rs"), "fn main() {}\n").unwrap();
        let store = Arc::new(
            GraphStore::open(&db_dir.path().join("t.db"), "test-model", 2)
                .await
                .unwrap(),
        );
        assert!(
            scan_project(&src_dir, project.path(), &store)
                .await
                .unwrap()
        );
        let indexed = store.indexed_file_mtimes().await.unwrap();

        // Triggering a deterministic walk error without permission or process changes
        std::fs::remove_dir_all(&src_dir).unwrap();
        assert!(
            !scan_project(&src_dir, project.path(), &store)
                .await
                .unwrap()
        );
        assert_eq!(store.indexed_file_mtimes().await.unwrap(), indexed);
        assert!(!store.file_symbols("src/main.rs").await.unwrap().is_empty());

        // Restoring complete traversal before pruning the deleted file
        std::fs::create_dir(&src_dir).unwrap();
        assert!(
            scan_project(&src_dir, project.path(), &store)
                .await
                .unwrap()
        );
        assert!(store.indexed_file_mtimes().await.unwrap().is_empty());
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
        std::fs::write(project.join("outside.rs"), "fn outside() {}\n").unwrap();

        let store = Arc::new(
            GraphStore::open(&db_dir.path().join("t.db"), "test-model", 2)
                .await
                .unwrap(),
        );
        assert!(scan_project(&project, &project, &store).await.unwrap());
        std::fs::remove_file(main_path).unwrap();
        assert!(scan_project(&src_dir, &project, &store).await.unwrap());

        let files: HashSet<_> = store
            .indexed_file_mtimes()
            .await
            .unwrap()
            .into_keys()
            .collect();
        assert_eq!(files, HashSet::from(["outside.rs".to_owned()]));
        assert!(!scan_project(&project, &project, &store).await.unwrap());
    }
}
