use std::{
    collections::HashSet,
    fs::{File, Metadata},
    io::Read,
    os::fd::AsFd,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use anyhow::{Context, Result, anyhow, bail};
use ignore::WalkBuilder;
use rustix::fs::{Mode, OFlags, open, openat};
use tokio::task::JoinSet;

use crate::{
    db::{GraphStore, Language},
    parser,
};

/// Publishes calls for committed files even when other files failed to scan.
pub async fn index_project(
    walk_root: &Path,
    project_root: &Path,
    store: &Arc<GraphStore>,
    force: bool,
) -> Result<()> {
    let scan = scan_project(walk_root, project_root, store, force).await;
    let calls = resolve_call_graph(store, force).await;
    match (scan, calls) {
        (Err(scan), Err(calls)) => bail!("{scan:#}; call-graph rebuild failed: {calls:#}"),
        (Err(scan), _) => Err(scan),
        (Ok(_), calls) => calls,
    }
}

/// Scans all supported source files under `walk_root` and stores paths relative
/// to `project_root`.
///
/// Skips ignored, hidden-directory, and nonregular entries. Retains unseen indexed
/// files on incomplete traversal. Returns whether any files were indexed or removed.
pub async fn scan_project(
    walk_root: &Path,
    project_root: &Path,
    store: &Arc<GraphStore>,
    force: bool,
) -> Result<bool> {
    let relative = walk_root.strip_prefix(project_root)?;
    let scan = scan_paths(
        project_root,
        store,
        HashSet::from([relative.to_owned()]),
        false,
        force,
    )
    .await?;
    if let Some(error) = scan.failed.iter().find_map(|path| file_key(path).err()) {
        return Err(error);
    }
    if !scan.failed.is_empty() || !scan.walk_complete {
        bail!("index scan incomplete; unreadable or unseen files may retain stale entries");
    }
    Ok(scan.changed)
}

pub(super) struct ScanReport {
    changed: bool,
    pub(super) failed: HashSet<PathBuf>,
    pub(super) walk_complete: bool,
}

/// Scans relative paths using the project's ignore rules, optionally reconciling the full tree.
/// Forces reparsing only within `paths`, even during a full reconciliation.
pub(super) async fn scan_paths(
    project_root: &Path,
    store: &Arc<GraphStore>,
    paths: HashSet<PathBuf>,
    reconcile_all: bool,
    force: bool,
) -> Result<ScanReport> {
    tracing::info!(project_root = %project_root.display(), "starting project scan");
    let reconcile_all = reconcile_all || paths.contains(Path::new(""));
    let indexed_mtimes = if reconcile_all {
        store.indexed_file_mtimes().await?
    } else {
        let scopes: Vec<PathBuf> = paths
            .iter()
            .map(|path| path.components().collect())
            .collect();
        store
            .scoped_file_mtimes(scopes.iter().filter_map(|path| file_key(path).ok()))
            .await?
    };
    let root = project_root.to_path_buf();
    let root_dir = Arc::new(File::from(
        open(
            &root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .with_context(|| format!("opening project root {}", root.display()))?,
    ));

    // NOTE: Collecting metadata before bounded parsing; stream if path memory becomes limiting
    let (files, skipped, unseen, walk_complete, mut failed) = tokio::task::spawn_blocking(move || {
        let mut files = Vec::new();
        let mut seen = HashSet::new();
        let mut skipped = 0usize;
        let mut walk_complete = true;
        let mut failed = HashSet::new();
        let parents: HashSet<_> = paths.iter().flat_map(|path| path.ancestors().skip(1)).map(Path::to_path_buf).collect();
        let filter_root = root.clone();
        let filter_paths = paths.clone();
        let mut walk = WalkBuilder::new(&root);
        walk.follow_links(false)
            .hidden(false)
            .parents(false)
            .ignore(false)
            .git_ignore(true)
            .git_global(false)
            .git_exclude(false)
            .require_git(false)
            .filter_entry(move |entry| {
                let Ok(rel) = entry.path().strip_prefix(&filter_root) else { return false };
                if entry.depth() != 0 && entry.file_type().is_some_and(|kind| kind.is_dir())
                    && entry.file_name().as_encoded_bytes().starts_with(b".")
                {
                    return false;
                }
                reconcile_all || parents.contains(rel) || in_scope(rel, &filter_paths)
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
            let Ok(relative) = path.strip_prefix(&root) else { continue };
            let scoped = (!reconcile_all || force) && in_scope(relative, &paths);
            if !reconcile_all && !scoped {
                continue;
            }
            let rel = match file_key(relative) {
                Ok(key) => key.to_owned(),
                Err(error) => {
                    tracing::warn!(%error, "skipping unsupported source path");
                    failed.insert(relative.to_owned());
                    continue;
                }
            };
            seen.insert(rel.clone());
            let mtime = match entry.metadata().map_err(anyhow::Error::from).and_then(metadata_mtime) {
                Ok(m) => m,
                Err(e) => {
                    failed.insert(relative.to_owned());
                    tracing::warn!(file = %rel, error = %e, "mtime read failed; retaining index entry");
                    continue;
                }
            };
            if !(force && scoped) && indexed_mtimes.get(&rel) == Some(&mtime) {
                skipped += 1;
                continue;
            }
            files.push((relative.to_path_buf(), rel, lang));
        }

        let unseen: Vec<_> = indexed_mtimes
            .into_keys()
            .filter(|rel| (reconcile_all || in_scope(Path::new(rel), &paths)) && !seen.contains(rel))
            .collect();
        (files, skipped, unseen, walk_complete, failed)
    })
    .await
    .context("project traversal task failed; unseen indexed files retained")?;

    let mut indexed = 0usize;
    let mut tasks = JoinSet::new();
    let max_in_flight = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    for (path, rel, lang) in files {
        let store = Arc::clone(store);
        let root_dir = Arc::clone(&root_dir);
        tasks.spawn(async move {
            let result = index_one(&root_dir, path.clone(), &rel, lang, &store).await;
            (path, result)
        });
        if tasks.len() >= max_in_flight {
            collect_scan_task(&mut tasks, &mut indexed, &mut failed).await;
        }
    }

    while !tasks.is_empty() {
        collect_scan_task(&mut tasks, &mut indexed, &mut failed).await;
    }

    // Removing unseen indexed files only after complete traversal
    let mut removed = 0usize;
    if walk_complete {
        for rel in unseen {
            if let Err(error) = store.delete_file(&rel).await {
                tracing::warn!(file = %rel, %error, "index removal failed");
                failed.insert(PathBuf::from(rel));
            } else {
                removed += 1;
            }
        }
    } else {
        tracing::warn!(project_root = %project_root.display(), "skipping index pruning because traversal was incomplete; unseen indexed files retained");
        // Preserving forced retries for same-mtime edits hidden by a walk error
        failed.extend(unseen.into_iter().map(PathBuf::from));
    }

    tracing::info!(
        indexed,
        skipped,
        removed,
        walk_complete,
        "project scan finished"
    );
    Ok(ScanReport {
        changed: indexed > 0 || removed > 0,
        failed,
        walk_complete,
    })
}

fn in_scope(path: &Path, paths: &HashSet<PathBuf>) -> bool {
    path.ancestors().any(|ancestor| paths.contains(ancestor))
}

/// Parses and indexes a single source file.
///
/// Returns (node_count, edge_count) on success.
async fn index_one(
    root: &Arc<File>,
    path: PathBuf,
    rel: &str,
    lang: Language,
    store: &GraphStore,
) -> Result<(usize, usize)> {
    let root = Arc::clone(root);
    let rel_owned = rel.to_owned();
    let (result, mtime) = tokio::task::spawn_blocking(move || {
        let mut file = open_source(&root, &path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            bail!("source is not a regular file");
        }
        let mtime = metadata_mtime(meta)?;
        let mut source = String::new();
        file.read_to_string(&mut source)?;
        Ok::<_, anyhow::Error>((parser::parse_file(&source, &rel_owned, lang), mtime))
    })
    .await??;
    let counts = (result.nodes.len(), result.edges.len());
    store.index_file(rel, lang, mtime, result).await?;
    Ok(counts)
}

/// Opens a source under the root descriptor without following replaced directory entries.
fn open_source(root: &File, path: &Path) -> Result<File> {
    let mut parts = path.components().peekable();
    let mut dir = None;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            bail!("source path is not project-relative")
        };
        let parent = dir.as_ref().map_or(root.as_fd(), AsFd::as_fd);
        if parts.peek().is_none() {
            // Avoiding a blocking open if the entry was replaced by a FIFO during traversal
            return Ok(File::from(openat(
                parent,
                name,
                flags | OFlags::NONBLOCK,
                Mode::empty(),
            )?));
        }
        dir = Some(openat(
            parent,
            name,
            flags | OFlags::DIRECTORY,
            Mode::empty(),
        )?);
    }
    bail!("source path is empty")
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
    tasks: &mut JoinSet<(PathBuf, Result<(usize, usize)>)>,
    indexed: &mut usize,
    failed: &mut HashSet<PathBuf>,
) {
    match tasks.join_next().await {
        Some(Ok((path, Ok((nodes, edges))))) => {
            tracing::debug!(file = %path.display(), nodes, edges, "indexed");
            *indexed += 1;
        }
        Some(Ok((path, Err(error)))) => {
            tracing::warn!(file = %path.display(), %error, "index failed");
            failed.insert(path);
        }
        Some(Err(error)) => {
            // A lost task has no path, so only a full retry is safe
            tracing::warn!(%error, "index task failed");
            failed.insert(PathBuf::new());
        }
        None => {}
    }
}

/// Resolves stale call-graph edges from persisted call sites.
pub async fn resolve_call_graph(store: &GraphStore, force: bool) -> Result<()> {
    store.rebuild_calls(force, resolve_raw_callee).await
}

/// Resolves a raw callee text to a single project FQN, or returns None when
/// the call is external or ambiguous.
///
/// Resolution strategy:
/// 1. Extract the short name (last segment after "::" or ".").
/// 2. For explicitly scoped Rust calls, match exact FQNs or module paths.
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

    // Looking up an exact key by its declared name, without the collision ordinal
    if let Some((prefix, _)) = raw.split_once(".rs::")
        && caller_fqn
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with(".rs::"))
    {
        let name = short
            .rsplit_once('#')
            .filter(|(_, ordinal)| {
                !ordinal.is_empty() && ordinal.bytes().all(|byte| byte.is_ascii_digit())
            })
            .map_or(short, |(name, _)| name);
        return name_idx
            .get(name)?
            .iter()
            .find(|fqn| fqn.as_str() == raw)
            .cloned();
    }

    // Rejecting unbound relative paths, including sites from older indexes
    if raw.starts_with("self::") || raw.starts_with("super::") || raw.starts_with("Self::") {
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
    if raw.contains("::") {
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

/// Resolves and checks the directory before creating project storage.
pub(crate) fn canonical_project_root(root: &Path) -> Result<PathBuf> {
    let path = root
        .canonicalize()
        .with_context(|| format!("resolving project root {}", root.display()))?;
    if !path.metadata()?.is_dir() {
        bail!("project root is not a directory: {}", path.display());
    }
    Ok(path)
}

/// Resolves an explicit index target to a directory or a supported source file.
pub(crate) fn resolve_index_target(path: Option<&str>, root: &Path) -> Result<PathBuf> {
    let Some(path) = path else {
        return Ok(root.to_path_buf());
    };
    let target = root.join(resolve_project_relative_path(Path::new(path), root)?);
    let meta = target.symlink_metadata()?;
    if !(meta.is_dir() || meta.is_file() && parser::language_from_path(&target).is_some()) {
        bail!(
            "index target is not a directory or supported source file: {}",
            target.display()
        );
    }
    Ok(target)
}

/// Returns the exact UTF-8 key for a project-relative path.
pub(crate) fn file_key(relative: &Path) -> Result<&str> {
    relative
        .to_str()
        .ok_or_else(|| anyhow!("source path is not valid UTF-8: {relative:?}"))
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

#[cfg(test)]
mod tests {
    use std::{
        collections::{HashMap, HashSet},
        fs::{self, File, FileTimes},
        path::{Path, PathBuf},
        sync::Arc,
        time::{Duration, SystemTime},
    };

    use super::{
        index_project, metadata_mtime, open_source, resolve_call_graph,
        resolve_project_relative_path, resolve_raw_callee, scan_project,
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
    fn source_open_rejects_symlink_components() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(dir.path().join("external.rs"), "fn external() {}").unwrap();
        symlink(dir.path(), root.join("alias")).unwrap();
        symlink(dir.path().join("external.rs"), root.join("alias.rs")).unwrap();
        let handle = File::open(&root).unwrap();

        assert!(open_source(&handle, Path::new("alias/external.rs")).is_err());
        assert!(open_source(&handle, Path::new("alias.rs")).is_err());
        assert!(open_source(&handle, Path::new("../external.rs")).is_err());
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

    #[test]
    fn rust_relative_sites_without_an_exact_target_do_not_fall_back() {
        let names = HashMap::from([("target".to_owned(), vec!["src/lib.rs::target".to_owned()])]);
        for raw in ["self::target", "super::target", "src/lib.rs::inner::target"] {
            assert_eq!(
                resolve_raw_callee(raw, "src/lib.rs::inner::caller", &names),
                None
            );
        }
    }

    #[test]
    fn rust_exact_method_key_does_not_fall_back_to_a_suffix_match() {
        let raw = "Self::lib.rs::S::make";
        let caller = "Self::lib.rs::S::run";
        let names = HashMap::from([("make".to_owned(), vec![format!("other::{raw}")])]);
        assert_eq!(resolve_raw_callee(raw, caller, &names), None);

        let names = HashMap::from([("make".to_owned(), vec![raw.to_owned()])]);
        assert_eq!(
            resolve_raw_callee(raw, caller, &names),
            Some(raw.to_owned())
        );
    }

    #[tokio::test]
    async fn rust_relative_calls_resolve_only_in_their_lexical_scope() {
        let db_dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(GraphStore::open(&db_dir.path().join("t.db")).await.unwrap());
        let file = "src/lib.rs";
        let source = r#"
            fn target() {}
            fn call_root() { self::target(); super::parent_only(); }
            mod outer {
                fn target() {}
                fn parent_only() {}
                const CALLBACK: fn() = target;
                struct Service;
                impl Service { fn run() {} }
                mod inner {
                    fn target() {}
                    fn inner_only() {}
                    fn call_local() { self::target(); self::parent_only(); }
                    fn call_parent() {
                        super::target();
                        super::inner_only();
                        super::CALLBACK();
                        super::Service::run();
                    }
                }
            }
        "#;
        store
            .index_file(
                file,
                Language::Rust,
                1,
                crate::parser::parse_rust(source, file),
            )
            .await
            .unwrap();
        resolve_call_graph(&store, false).await.unwrap();

        for (caller, target) in [
            ("call_root", "target"),
            ("outer::inner::call_local", "outer::inner::target"),
            ("outer::inner::call_parent", "outer::target"),
        ] {
            assert_eq!(
                store
                    .callees(&format!("{file}::{caller}"))
                    .await
                    .unwrap()
                    .rows,
                vec![(format!("{file}::{target}"), EdgeKind::Calls)],
                "{caller}"
            );
        }
    }

    #[tokio::test]
    async fn parser_scope_edges_survive_persistence() {
        let db_dir = tempfile::TempDir::new().unwrap();
        let db_path = db_dir.path().join("t.db");
        let store = GraphStore::open(&db_path).await.unwrap();
        for (file, language, source) in [
            (
                "types.go",
                Language::Go,
                r#"
                package p
                func (*Box[T]) Run() { Visible() }
                type Box[T any] struct{}
                func Visible() {}
            "#,
            ),
            (
                "methods.go",
                Language::Go,
                r#"
                package p
                func (* /* pointer */ Box[T]) Start() { Visible() }
                func _() { Visible() }
            "#,
            ),
            (
                "src/lib.rs",
                Language::Rust,
                r#"
                use std::{fmt, io};
                mod external;
                use external::External;
                struct S;
                trait Contract { fn step(); fn worker(); }
                impl S { fn unbound() {} }
                mod nested {
                    struct S;
                    fn module_target() {}
                    impl super::S {
                        fn run() { Self::make(); self::module_target(); Self::unbound(); }
                        fn make() {}
                    }
                    impl S { fn make() {} }
                }
                mod grouped {
                    use super::{Contract, S};
                    impl Contract for S {
                        fn step() { Self::worker(); }
                        fn worker() {}
                    }
                }
                impl External { fn elsewhere() { visible(); } }
                struct Boxed<T>(T);
                impl Boxed<u8> {
                    fn build() { Self::factory(); }
                    fn factory() {}
                }
                mod numbers { impl super::Boxed<u16> { fn factory() {} } }
                #[cfg(feature = "alt")]
                impl Boxed<u32> {
                    fn alternate() { Self::factory(); }
                    fn factory() {}
                }
                #[cfg(not(feature = "alt"))]
                impl Boxed<u32> { fn factory() {} }
                struct Shadow;
                trait Shadowed { fn target(); fn step(); }
                impl Shadowed for Shadow {
                    fn target() {}
                    fn step() { Self::target(); }
                }
                impl Shadow { fn target() {} }
                fn visible() {}
                fn hidden() {}
                fn outer() {
                    use std::fs::read;
                    fn inner() { use std::path::Path; hidden(); }
                    let _closure = || hidden();
                    if true { use std::time::Duration; visible(); }
                }
            "#,
            ),
            ("src/external.rs", Language::Rust, "pub struct External;"),
            (
                "app.py",
                Language::Python,
                r#"
import os
try:
    import orjson as json
except ImportError:
    import json

def visible(): pass
def hidden(): pass
def default(): pass
def lambda_default(): pass
def outer():
    from pathlib import (Path, PurePath)
    def inner(value=default()):
        import typing
        hidden()
    deferred = lambda value=lambda_default(): hidden()
    if True:
        visible()
            "#,
            ),
        ] {
            let parsed = crate::parser::parse_file(source, file, language);
            let fqns: HashSet<_> = parsed.nodes.iter().map(|node| node.fqn.as_str()).collect();
            for source in parsed
                .edges
                .iter()
                .map(|edge| &edge.from_fqn)
                .chain(parsed.call_sites.iter().map(|(caller, _)| caller))
            {
                assert!(fqns.contains(source.as_str()), "missing source {source}");
            }
            store.index_file(file, language, 1, parsed).await.unwrap();
        }
        drop(store);
        let store = GraphStore::open(&db_path).await.unwrap();
        resolve_call_graph(&store, false).await.unwrap();

        for (method, parent) in [
            ("types.go::Box::Run", "types.go::Box"),
            ("methods.go::Box::Start", "methods.go"),
            ("src/lib.rs::S::run", "src/lib.rs::S"),
            ("src/lib.rs::S::Contract::step", "src/lib.rs::S"),
            ("src/lib.rs::Shadow::Shadowed::step", "src/lib.rs::Shadow"),
            ("src/lib.rs::External::elsewhere", "src/lib.rs"),
        ] {
            let parents: Vec<_> = store
                .callers(method)
                .await
                .unwrap()
                .rows
                .into_iter()
                .filter(|edge| edge.kind == EdgeKind::Contains)
                .map(|edge| edge.from_node.fqn)
                .collect();
            assert_eq!(parents, [parent], "{method}");
        }

        for (caller, expected) in [
            ("types.go::Box::Run", &["types.go::Visible"][..]),
            ("methods.go::Box::Start", &["types.go::Visible"][..]),
            (
                "src/lib.rs::S::run",
                &["src/lib.rs::S::make", "src/lib.rs::nested::module_target"][..],
            ),
            (
                "src/lib.rs::S::Contract::step",
                &["src/lib.rs::S::Contract::worker"][..],
            ),
            (
                "src/lib.rs::External::elsewhere",
                &["src/lib.rs::visible"][..],
            ),
            (
                "src/lib.rs::Boxed::build",
                &["src/lib.rs::Boxed<u8>::factory"][..],
            ),
            (
                "src/lib.rs::Boxed::alternate",
                &["src/lib.rs::Boxed<u32>::factory#1"][..],
            ),
            ("src/lib.rs::Shadow::Shadowed::step", &[][..]),
            ("src/lib.rs::outer", &["src/lib.rs::visible"][..]),
            (
                "app.py::outer",
                &[
                    "app.py::default",
                    "app.py::lambda_default",
                    "app.py::visible",
                ][..],
            ),
        ] {
            let calls: Vec<_> = store
                .callees(caller)
                .await
                .unwrap()
                .rows
                .into_iter()
                .filter(|(_, kind)| *kind == EdgeKind::Calls)
                .map(|(fqn, _)| fqn)
                .collect();
            assert_eq!(calls, expected, "{caller}");
        }

        for (file, expected) in [
            (
                "src/lib.rs",
                &[
                    "external::External",
                    "std::fs::read",
                    "std::path::Path",
                    "std::time::Duration",
                    "std::{fmt, io}",
                    "super::{Contract, S}",
                ][..],
            ),
            ("app.py", &["json", "orjson", "os", "pathlib", "typing"][..]),
        ] {
            let imports: Vec<_> = store
                .callees(file)
                .await
                .unwrap()
                .rows
                .into_iter()
                .filter(|(_, kind)| *kind == EdgeKind::Imports)
                .map(|(path, _)| path)
                .collect();
            assert_eq!(imports, expected, "{file}");
        }
    }

    #[tokio::test]
    async fn resolve_call_graph_uses_persisted_sites_without_source() {
        let db_dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(GraphStore::open(&db_dir.path().join("t.db")).await.unwrap());
        let node = |name: &str, fqn: &str| ParsedNode {
            kind: NodeKind::Fn,
            name: name.into(),
            fqn: fqn.into(),
            line: 1,
            col: 0,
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

        resolve_call_graph(&store, false).await.unwrap();

        let callees = store.callees("src/lib.rs::caller").await.unwrap();
        assert_eq!(
            callees.rows,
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
        std::fs::create_dir_all(src_dir.join(".cache")).unwrap();
        std::fs::write(src_dir.join(".cache/cached.rs"), "fn cached() {}\n").unwrap();
        let main_path = src_dir.join("main.rs");
        std::fs::write(project.join(".gitignore"), "generated/\n").unwrap();
        std::fs::write(src_dir.join(".gitignore"), "gen/\n").unwrap();
        std::fs::write(&main_path, "fn main() {}\n").unwrap();
        std::fs::write(generated_dir.join("generated.rs"), "fn generated() {}\n").unwrap();
        std::fs::write(nested_generated_dir.join("nested.rs"), "fn nested() {}\n").unwrap();

        let store = Arc::new(GraphStore::open(&db_dir.path().join("t.db")).await.unwrap());
        assert!(
            scan_project(&project, &project, &store, false)
                .await
                .unwrap()
        );
        assert!(
            !scan_project(&project, &project, &store, false)
                .await
                .unwrap()
        );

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
            Some(&metadata_mtime(main_path.metadata().unwrap()).unwrap())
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
        let store = Arc::new(GraphStore::open(&db_dir.path().join("t.db")).await.unwrap());
        assert!(
            scan_project(project.path(), project.path(), &store, false)
                .await
                .unwrap()
        );
        std::fs::write(&source, "fn after() {}\n").unwrap();
        set_mtime(200);
        assert!(
            scan_project(project.path(), project.path(), &store, false)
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

        let store = Arc::new(GraphStore::open(&db_dir.path().join("t.db")).await.unwrap());
        scan_project(&src_dir, &project, &store, false)
            .await
            .unwrap();

        let files: HashSet<_> = store
            .indexed_file_mtimes()
            .await
            .unwrap()
            .into_keys()
            .collect();
        assert_eq!(files, HashSet::from(["src/main.rs".to_owned()]));
    }

    #[tokio::test]
    async fn scan_retains_indexed_files_on_read_and_walk_errors() {
        let workspace = tempfile::TempDir::new().unwrap();
        let root = workspace.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let source = root.join("main.rs");
        std::fs::write(&source, "fn main() {}\n").unwrap();
        let store = Arc::new(
            GraphStore::open(&workspace.path().join("t.db"))
                .await
                .unwrap(),
        );
        assert!(scan_project(&root, &root, &store, false).await.unwrap());
        let indexed = store.indexed_file_mtimes().await.unwrap();

        std::fs::write(&source, [0xff]).unwrap();
        assert!(scan_project(&root, &root, &store, true).await.is_err());
        assert_eq!(store.indexed_file_mtimes().await.unwrap(), indexed);
        assert!(!store.file_symbols("main.rs").await.unwrap().is_empty());

        std::fs::remove_dir_all(&root).unwrap();
        assert!(scan_project(&root, &root, &store, false).await.is_err());
        assert_eq!(store.indexed_file_mtimes().await.unwrap(), indexed);

        std::fs::create_dir(&root).unwrap();
        assert!(scan_project(&root, &root, &store, false).await.unwrap());
        assert!(store.indexed_file_mtimes().await.unwrap().is_empty());
    }

    #[test]
    fn file_key_rejects_non_utf8_instead_of_aliasing_valid_names() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let invalid = Path::new(OsStr::from_bytes(b"a\xff.rs"));
        let error = super::file_key(invalid).unwrap_err();
        assert!(error.to_string().contains("source path is not valid UTF-8"));
        assert_eq!(super::file_key(Path::new("a�.rs")).unwrap(), "a�.rs");
    }

    #[tokio::test]
    async fn scoped_index_repairs_ambiguity_in_unscanned_callers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = Arc::new(GraphStore::open(&root.join("test.db")).await.unwrap());
        let scope = root.join("scope");
        fs::create_dir(&scope).unwrap();
        fs::write(root.join("caller.rs"), "fn caller() { target(); }").unwrap();
        fs::write(root.join("original.rs"), "fn target() {}").unwrap();
        index_project(&root, &root, &store, false).await.unwrap();
        assert_eq!(
            store.callees("caller.rs::caller").await.unwrap().rows,
            [("original.rs::target".into(), EdgeKind::Calls)]
        );

        let duplicate = scope.join("duplicate.rs");
        fs::write(&duplicate, "fn target() {}").unwrap();
        index_project(&scope, &root, &store, false).await.unwrap();
        assert!(
            store
                .callees("caller.rs::caller")
                .await
                .unwrap()
                .rows
                .is_empty()
        );
        assert!(store.stats().await.unwrap().calls_current);

        fs::remove_file(&duplicate).unwrap();
        index_project(&scope, &root, &store, false).await.unwrap();
        assert_eq!(
            store.callees("caller.rs::caller").await.unwrap().rows,
            [("original.rs::target".into(), EdgeKind::Calls)]
        );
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

        let store = Arc::new(GraphStore::open(&db_dir.path().join("t.db")).await.unwrap());
        assert!(
            scan_project(&project, &project, &store, false)
                .await
                .unwrap()
        );
        std::fs::remove_file(main_path).unwrap();
        assert!(
            scan_project(&src_dir, &project, &store, false)
                .await
                .unwrap()
        );

        let files: HashSet<_> = store
            .indexed_file_mtimes()
            .await
            .unwrap()
            .into_keys()
            .collect();
        assert_eq!(files, HashSet::from(["outside.rs".to_owned()]));
        assert!(
            !scan_project(&project, &project, &store, false)
                .await
                .unwrap()
        );
    }
}
