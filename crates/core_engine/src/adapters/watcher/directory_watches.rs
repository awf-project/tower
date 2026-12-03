//! Inotify allocates a kernel watch per directory. Select those directories
//! with the index walker so excluded trees never consume the user's quota.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use notify::{RecommendedWatcher, RecursiveMode, Watcher, WatcherKind};

use super::{WatchEvent, WatcherError};
use crate::adapters::fs::{WorkspacePathExclusion, scan::TOWERIGNORE_FILE_NAME};

pub(super) struct DirectoryWatches {
    watcher: RecommendedWatcher,
    root: PathBuf,
    registered: HashSet<PathBuf>,
}

impl DirectoryWatches {
    pub(super) fn start(watcher: RecommendedWatcher, root: PathBuf) -> Result<Self, WatcherError> {
        let mut watches = Self {
            watcher,
            root: root.clone(),
            registered: HashSet::new(),
        };
        let mode = if RecommendedWatcher::kind() == WatcherKind::Inotify {
            RecursiveMode::NonRecursive
        } else {
            // FSEvents and ReadDirectoryChangesW can cover the tree with one root.
            RecursiveMode::Recursive
        };
        // Subscribe before reading the tree, including when the supplied root
        // is a symlink (the walker reports the root's own file type).
        watches
            .watcher
            .watch(&root, mode)
            .map_err(WatcherError::NotifyWatch)?;
        if mode == RecursiveMode::NonRecursive {
            watches.registered.insert(root.clone());
            watches.install(&root)?;
        }
        Ok(watches)
    }

    /// Return whether the index needs a catch-up for files that may have
    /// changed while their parent was unwatched.
    pub(super) fn update(&mut self, event: &WatchEvent) -> Result<bool, WatcherError> {
        if RecommendedWatcher::kind() != WatcherKind::Inotify {
            return Ok(false);
        }
        let (removed, arrived) = match event {
            WatchEvent::Delete(path) => (Some(path), None),
            WatchEvent::Create(path) | WatchEvent::Modify(path) => (None, Some(path)),
            WatchEvent::Rename { from, to } => (Some(from), Some(to)),
        };
        let mut reconcile = false;
        if let Some(path) = removed
            && self.registered.contains(path)
        {
            self.remove_below(path, |_| true)?;
            reconcile = true;
            // Delete notifications can arrive after the directory was recreated.
            if path.is_dir() {
                self.install(path)?;
            }
        }
        if let Some(path) = arrived
            && !matches!(event, WatchEvent::Modify(_))
            && !self.registered.contains(path)
            && path.is_dir()
        {
            reconcile |= self.install(path)?;
        }
        for path in removed.into_iter().chain(arrived) {
            if path
                .file_name()
                .is_some_and(|name| name == TOWERIGNORE_FILE_NAME)
                && let Some(parent) = path.parent()
                && self.registered.contains(parent)
            {
                // Release newly excluded watches before spending quota on newly
                // eligible directories. Re-read after subscribing to catch races.
                let mut eligible = HashSet::new();
                for entry in scoped_walk(&self.root, parent) {
                    let entry = entry?;
                    if entry.depth() == 0 || entry.file_type().is_some_and(|ty| ty.is_dir()) {
                        eligible.insert(entry.into_path());
                    }
                }
                self.remove_below(parent, |dir| !eligible.contains(dir))?;
                self.install(parent)?;
                reconcile = true;
            }
        }
        Ok(reconcile)
    }

    fn remove_below(
        &mut self,
        root: &Path,
        remove: impl Fn(&Path) -> bool,
    ) -> Result<(), WatcherError> {
        let stale: Vec<_> = self
            .registered
            .iter()
            .filter(|dir| dir.starts_with(root) && remove(dir))
            .cloned()
            .collect();
        for dir in stale {
            match self.watcher.unwatch(&dir) {
                Ok(()) => {}
                Err(error)
                    if matches!(
                        error.kind,
                        notify::ErrorKind::WatchNotFound | notify::ErrorKind::PathNotFound
                    ) => {}
                Err(error) => return Err(WatcherError::NotifyWatch(error)),
            }
            self.registered.remove(&dir);
        }
        Ok(())
    }

    fn install(&mut self, subtree: &Path) -> Result<bool, WatcherError> {
        let mut populated = false;
        for entry in scoped_walk(&self.root, subtree) {
            let entry = entry?;
            let Some(ty) = entry.file_type() else {
                continue;
            };
            if ty.is_file() {
                populated = true;
            } else if ty.is_dir() && !self.registered.contains(entry.path()) {
                match self
                    .watcher
                    .watch(entry.path(), RecursiveMode::NonRecursive)
                {
                    Ok(()) => {
                        self.registered.insert(entry.into_path());
                    }
                    Err(error)
                        if entry.path() != self.root
                            && matches!(error.kind, notify::ErrorKind::PathNotFound) => {}
                    Err(error) => return Err(WatcherError::NotifyWatch(error)),
                }
            }
        }
        Ok(populated)
    }
}

/// Start at the workspace root even for a newly arrived subtree. This applies
/// ancestor rules (including directory-only patterns) to the subtree itself.
fn scoped_walk(
    root: &Path,
    subtree: &Path,
) -> impl Iterator<Item = Result<ignore::DirEntry, WatcherError>> {
    let scope = subtree.to_owned();
    WorkspacePathExclusion::walk_builder(root)
        .filter_entry(move |entry| {
            (entry.depth() == 0 || !entry.file_name().as_encoded_bytes().starts_with(b"."))
                && (scope.starts_with(entry.path()) || entry.path().starts_with(&scope))
        })
        .build()
        .filter_map(move |result| match result {
            Ok(entry) => entry.path().starts_with(subtree).then_some(Ok(entry)),
            Err(error)
                if error.depth() != Some(0)
                    && error
                        .io_error()
                        .is_some_and(|io| io.kind() == ErrorKind::NotFound) =>
            {
                None
            }
            Err(error) => Some(Err(WatcherError::NotifyWatch(notify::Error::generic(
                &error.to_string(),
            )))),
        })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn inotify_subscriptions_follow_workspace_and_nested_ignore_rules() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for dir in [
            "node_modules/package/lib",
            "target/debug",
            "ai-shared-storage/data",
            ".git/objects",
            ".tower/db",
            "src/cache/private",
            "src/cache/keep",
            "src/empty",
            "git-only",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(
            root.join(".towerignore"),
            "target/\nnode_modules/\n/ai-shared-storage/\n",
        )
        .unwrap();
        fs::write(root.join(".gitignore"), "git-only/\n").unwrap();
        fs::write(root.join("src/.towerignore"), "cache/*\n!cache/keep/\n").unwrap();
        std::os::unix::fs::symlink(root.join("target"), root.join("alias")).unwrap();

        let mut watches =
            DirectoryWatches::start(notify::recommended_watcher(|_| {}).unwrap(), root.into())
                .unwrap();
        let assert_watched = |watches: &DirectoryWatches, expected: &[&str]| {
            let paths: HashSet<_> = watches
                .watcher
                .watched_paths()
                .unwrap()
                .into_iter()
                .map(|w| {
                    assert_eq!(w.recursive_mode, RecursiveMode::NonRecursive);
                    w.path
                })
                .collect();
            assert_eq!(paths, expected.iter().map(|p| root.join(p)).collect());
        };
        let initial = [
            "",
            "src",
            "src/cache",
            "src/cache/keep",
            "src/empty",
            "git-only",
        ];
        assert_watched(&watches, &initial);

        fs::create_dir_all(root.join("src/node_modules/new")).unwrap();
        watches
            .update(&WatchEvent::Create(root.join("src/node_modules")))
            .unwrap();
        assert_watched(&watches, &initial);

        fs::write(root.join("src/.towerignore"), "cache/keep/\n").unwrap();
        watches
            .update(&WatchEvent::Modify(root.join("src/.towerignore")))
            .unwrap();
        assert_watched(
            &watches,
            &[
                "",
                "src",
                "src/cache",
                "src/cache/private",
                "src/empty",
                "git-only",
            ],
        );
    }
}
