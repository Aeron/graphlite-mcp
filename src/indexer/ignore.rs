use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
    sync::RwLock,
};

use ignore::{
    Match,
    gitignore::{Gitignore, GitignoreBuilder},
};

/// Matches project ignore rules with cached `.gitignore` matchers.
pub struct IgnoreMatcher {
    root: PathBuf,
    cache: RwLock<HashMap<PathBuf, Gitignore>>,
}

impl IgnoreMatcher {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            cache: RwLock::new(HashMap::new()),
        }
    }

    pub fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        has_dot_dir_component(&self.root, path, is_dir) || self.is_gitignored(path, is_dir)
    }

    /// Drops cached rules before processing a new watcher batch.
    pub(super) fn clear(&self) {
        self.cache.write().expect("ignore cache poisoned").clear();
    }

    fn is_gitignored(&self, path: &Path, is_dir: bool) -> bool {
        let Ok(rel) = path.strip_prefix(&self.root) else {
            return false;
        };
        let parts: Vec<_> = rel
            .components()
            .filter_map(|component| match component {
                Component::Normal(part) => Some(part.to_os_string()),
                _ => None,
            })
            .collect();
        if parts.is_empty() {
            return false;
        }

        let mut matcher_dirs = vec![self.root.clone()];
        let mut current = self.root.clone();
        for part in &parts[..parts.len().saturating_sub(1)] {
            current.push(part);
            if self.matches(&matcher_dirs, &current, true) {
                return true;
            }
            matcher_dirs.push(current.clone());
        }

        self.matches(&matcher_dirs, path, is_dir)
    }

    fn matches(&self, matcher_dirs: &[PathBuf], path: &Path, is_dir: bool) -> bool {
        let mut ignored = false;
        for dir in matcher_dirs {
            match self.matcher_for(dir).matched(path, is_dir) {
                Match::Ignore(_) => ignored = true,
                Match::Whitelist(_) => ignored = false,
                Match::None => {}
            }
        }
        ignored
    }

    fn matcher_for(&self, dir: &Path) -> Gitignore {
        if let Some(matcher) = self.cache.read().expect("ignore cache poisoned").get(dir) {
            return matcher.clone();
        }

        let matcher = load_gitignore(dir);
        self.cache
            .write()
            .expect("ignore cache poisoned")
            .entry(dir.to_path_buf())
            .or_insert_with(|| matcher)
            .clone()
    }
}

fn load_gitignore(dir: &Path) -> Gitignore {
    let path = dir.join(".gitignore");
    if !path.is_file() {
        return Gitignore::empty();
    }

    let mut builder = GitignoreBuilder::new(dir);
    if let Some(error) = builder.add(&path) {
        tracing::warn!(file = %path.display(), error = %error, "gitignore parse warning");
    }
    match builder.build() {
        Ok(matcher) => matcher,
        Err(error) => {
            tracing::warn!(file = %path.display(), error = %error, "gitignore build failed");
            Gitignore::empty()
        }
    }
}

pub(super) fn has_dot_dir_component(root: &Path, path: &Path, is_dir: bool) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    let path = if is_dir {
        rel
    } else {
        rel.parent().unwrap_or_else(|| Path::new(""))
    };
    path.components().any(|component| match component {
        Component::Normal(part) => part.to_str().is_some_and(|name| name.starts_with('.')),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::IgnoreMatcher;

    #[test]
    fn matcher_uses_nested_gitignore_rules() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/gen")).unwrap();
        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(root.join("src/.gitignore"), "gen/\n").unwrap();

        let matcher = IgnoreMatcher::new(root);
        assert!(matcher.is_ignored(&root.join("target/main.rs"), false));
        assert!(matcher.is_ignored(&root.join("src/gen/main.rs"), false));
        assert!(!matcher.is_ignored(&root.join("src/main.rs"), false));
    }

    #[test]
    fn clear_refreshes_created_modified_and_deleted_rules() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let path = root.join("src/generated.rs");
        let matcher = IgnoreMatcher::new(root);

        assert!(!matcher.is_ignored(&path, false));
        std::fs::write(root.join("src/.gitignore"), "generated.rs\n").unwrap();
        matcher.clear();
        assert!(matcher.is_ignored(&path, false));

        std::fs::write(root.join("src/.gitignore"), "other.rs\n").unwrap();
        matcher.clear();
        assert!(!matcher.is_ignored(&path, false));

        std::fs::write(root.join("src/.gitignore"), "generated.rs\n").unwrap();
        matcher.clear();
        assert!(matcher.is_ignored(&path, false));
        std::fs::remove_file(root.join("src/.gitignore")).unwrap();
        matcher.clear();
        assert!(!matcher.is_ignored(&path, false));
    }

    #[test]
    fn ignored_parent_cannot_be_reincluded_by_child_gitignore() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("build")).unwrap();
        std::fs::write(root.join(".gitignore"), "build/\n").unwrap();
        std::fs::write(root.join("build/.gitignore"), "!keep.rs\n").unwrap();

        let matcher = IgnoreMatcher::new(root);
        assert!(matcher.is_ignored(&root.join("build/keep.rs"), false));
    }

    #[test]
    fn dot_directories_are_always_ignored() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let matcher = IgnoreMatcher::new(root);

        assert!(matcher.is_ignored(&root.join(".git/config"), false));
        assert!(matcher.is_ignored(&root.join("src/.cache/main.rs"), false));
        assert!(!matcher.is_ignored(&root.join(".env"), false));
    }
}
