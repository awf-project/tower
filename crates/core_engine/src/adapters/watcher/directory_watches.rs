//! Inotify allocates a kernel watch per directory. Select those directories
//! with the index walker so excluded trees never consume the user's quota.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use notify::{RecommendedWatcher, RecursiveMode, Watcher, WatcherKind};

use super::{WatchEvent, WatcherError};
use crate::adapters::config::user_towerignore_path;
use crate::adapters::fs::{WorkspacePathExclusion, scan::TOWERIGNORE_FILE_NAME};

pub(super) struct DirectoryWatches {
    watcher: RecommendedWatcher,
    root: PathBuf,
    registered: HashSet<PathBuf>,
    user_ignore_path: Option<PathBuf>,
    user_watch_dir: Option<PathBuf>,
}

impl DirectoryWatches {
    pub(super) fn start(watcher: RecommendedWatcher, root: PathBuf) -> Result<Self, WatcherError> {
        Self::start_with_user(watcher, root, user_towerignore_path())
    }

    /// [`start`] with the user-level ignore file supplied by the caller.
    pub(super) fn start_with_user(
        watcher: RecommendedWatcher,
        root: PathBuf,
        user_ignore_path: Option<PathBuf>,
    ) -> Result<Self, WatcherError> {
        let mut watches = Self {
            watcher,
            root: root.clone(),
            registered: HashSet::new(),
            user_ignore_path,
            user_watch_dir: None,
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
        watches.ensure_user_watch()?;
        Ok(watches)
    }

    /// Return whether the index needs a catch-up for files that may have
    /// changed while their parent was unwatched.
    pub(super) fn update(&mut self, event: &WatchEvent) -> Result<bool, WatcherError> {
        let is_inotify = RecommendedWatcher::kind() == WatcherKind::Inotify;
        let user_path = self.user_ignore_path.clone();
        let user_file_changed = user_path
            .as_deref()
            .is_some_and(|path| event_mentions_path(event, path));
        let user_ancestor_changed = user_path
            .as_deref()
            .is_some_and(|path| event_mentions_ancestor(event, path));
        if user_path
            .as_deref()
            .is_some_and(|path| event_replaces_ancestor(event, path))
        {
            // A watched ancestor may have been renamed away and replaced at
            // the same pathname, so the existing inode watch is stale.
            self.release_user_watch();
        }
        let user_policy_changed = user_file_changed || user_ancestor_changed;
        if user_policy_changed {
            self.ensure_user_watch()?;
            if is_inotify {
                let root = self.root.clone();
                self.refresh(&root)?;
            }
        }
        let mut reconcile = user_policy_changed;
        if !is_inotify {
            return Ok(reconcile);
        }
        let (removed, arrived) = match event {
            WatchEvent::Delete(path) => (Some(path), None),
            WatchEvent::Create(path) | WatchEvent::Modify(path) => (None, Some(path)),
            WatchEvent::Rename { from, to } => (Some(from), Some(to)),
        };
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
            && path.starts_with(&self.root)
            && !matches!(event, WatchEvent::Modify(_))
            && !self.registered.contains(path)
            && path.is_dir()
        {
            reconcile |= self.install(path)?;
        }
        for path in removed.into_iter().chain(arrived) {
            if user_path.as_deref() == Some(path.as_path()) {
                continue;
            }
            if path
                .file_name()
                .is_some_and(|name| name == TOWERIGNORE_FILE_NAME)
                && let Some(parent) = path.parent()
                && self.registered.contains(parent)
            {
                reconcile |= self.refresh(parent)?;
            }
        }
        // Workspace reconciliation can drop a directory that also hosts the
        // user file; restore its watch when needed.
        self.ensure_user_watch()?;
        Ok(reconcile)
    }

    fn ensure_user_watch(&mut self) -> Result<(), WatcherError> {
        let Some(user_path) = self.user_ignore_path.as_deref() else {
            self.release_user_watch();
            return Ok(());
        };
        let Some(watch_dir) = existing_watch_directory(user_path) else {
            self.release_user_watch();
            return Ok(());
        };
        let is_inotify = RecommendedWatcher::kind() == WatcherKind::Inotify;
        if self.registered.contains(&watch_dir)
            || (!is_inotify && watch_dir.starts_with(&self.root))
        {
            self.release_user_watch();
            return Ok(());
        }
        if self.user_watch_dir.as_deref() == Some(watch_dir.as_path()) {
            return Ok(());
        }
        let mode = if is_inotify {
            RecursiveMode::NonRecursive
        } else {
            RecursiveMode::Recursive
        };
        match self.watcher.watch(&watch_dir, mode) {
            Ok(()) => {
                if let Some(previous) = self.user_watch_dir.replace(watch_dir)
                    && previous != self.root
                    && !self.registered.contains(&previous)
                    && (is_inotify || !previous.starts_with(&self.root))
                {
                    let _ = self.watcher.unwatch(&previous);
                }
            }
            Err(error) => {
                eprintln!(
                    "tower: warning: could not watch {} for the user .towerignore: {error}",
                    watch_dir.display()
                );
            }
        }
        Ok(())
    }

    fn release_user_watch(&mut self) {
        if let Some(previous) = self.user_watch_dir.take() {
            let is_inotify = RecommendedWatcher::kind() == WatcherKind::Inotify;
            if previous != self.root
                && !self.registered.contains(&previous)
                && (is_inotify || !previous.starts_with(&self.root))
            {
                let _ = self.watcher.unwatch(&previous);
            }
        }
    }

    /// Re-read the exclusion rules below `scope`, releasing newly excluded
    /// watches before spending quota on newly eligible directories.
    fn refresh(&mut self, scope: &Path) -> Result<bool, WatcherError> {
        let mut eligible = HashSet::new();
        for entry in scoped_walk(&self.root, scope, self.user_ignore_path.as_deref()) {
            let entry = entry?;
            if entry.depth() == 0 || entry.file_type().is_some_and(|ty| ty.is_dir()) {
                eligible.insert(entry.into_path());
            }
        }
        self.remove_below(scope, |dir| !eligible.contains(dir))?;
        self.install(scope)?;
        Ok(true)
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
        for entry in scoped_walk(&self.root, subtree, self.user_ignore_path.as_deref()) {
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

fn event_mentions_path(event: &WatchEvent, target: &Path) -> bool {
    match event {
        WatchEvent::Create(path) | WatchEvent::Modify(path) | WatchEvent::Delete(path) => {
            path.as_path() == target
        }
        WatchEvent::Rename { from, to } => from.as_path() == target || to.as_path() == target,
    }
}

fn event_mentions_ancestor(event: &WatchEvent, target: &Path) -> bool {
    let is_ancestor = |path: &Path| path != target && target.starts_with(path);
    match event {
        WatchEvent::Create(path) | WatchEvent::Modify(path) | WatchEvent::Delete(path) => {
            is_ancestor(path)
        }
        WatchEvent::Rename { from, to } => is_ancestor(from) || is_ancestor(to),
    }
}

fn event_replaces_ancestor(event: &WatchEvent, target: &Path) -> bool {
    let is_ancestor = |path: &Path| path != target && target.starts_with(path);
    match event {
        WatchEvent::Create(path) | WatchEvent::Delete(path) => is_ancestor(path),
        WatchEvent::Rename { from, to } => is_ancestor(from) || is_ancestor(to),
        WatchEvent::Modify(_) => false,
    }
}

/// Nearest existing directory from the user file's parent upward that can be
/// watched to observe the file (or its missing parent directories) appearing.
fn existing_watch_directory(user_path: &Path) -> Option<PathBuf> {
    let parent = user_path.parent()?;
    if parent.is_dir() {
        return Some(parent.to_path_buf());
    }
    let mut candidate = parent;
    loop {
        if candidate.is_dir() && candidate.parent().is_some() {
            return Some(candidate.to_path_buf());
        }
        candidate = candidate.parent()?;
    }
}

/// Start at the workspace root even for a newly arrived subtree. This applies
/// ancestor rules (including directory-only patterns) to the subtree itself.
fn scoped_walk<'a>(
    root: &'a Path,
    subtree: &'a Path,
    user_ignore_path: Option<&'a Path>,
) -> impl Iterator<Item = Result<ignore::DirEntry, WatcherError>> + 'a {
    let scope = subtree.to_owned();
    WorkspacePathExclusion::walk_builder_with_user(root, user_ignore_path)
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

    #[test]
    fn inotify_follows_user_level_ignore_file_changes() {
        let workspace = tempfile::tempdir().unwrap();
        let user_dir = tempfile::tempdir().unwrap();
        let root = workspace.path();
        for dir in ["src", "cache/inner"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("cache/inner/data.bin"), b"data").unwrap();
        let user_ignore = user_dir.path().join(".towerignore");

        let mut watches = DirectoryWatches::start_with_user(
            notify::recommended_watcher(|_| {}).unwrap(),
            root.into(),
            Some(user_ignore.clone()),
        )
        .unwrap();
        let watched = |watches: &DirectoryWatches| -> HashSet<PathBuf> {
            watches
                .watcher
                .watched_paths()
                .unwrap()
                .into_iter()
                .map(|w| w.path)
                .collect()
        };
        let workspace_watched = |watches: &DirectoryWatches| -> HashSet<PathBuf> {
            watched(watches)
                .into_iter()
                .filter(|path| path.starts_with(root))
                .collect()
        };
        assert!(watched(&watches).contains(user_dir.path()));
        assert_eq!(
            workspace_watched(&watches),
            ["", "src", "cache", "cache/inner"]
                .map(|dir| root.join(dir))
                .into_iter()
                .collect()
        );

        fs::write(&user_ignore, "cache/\n").unwrap();
        assert!(
            watches
                .update(&WatchEvent::Create(user_ignore.clone()))
                .unwrap()
        );
        assert_eq!(
            workspace_watched(&watches),
            ["", "src"].map(|dir| root.join(dir)).into_iter().collect()
        );

        fs::write(&user_ignore, "src/\n").unwrap();
        assert!(
            watches
                .update(&WatchEvent::Modify(user_ignore.clone()))
                .unwrap()
        );
        assert_eq!(
            workspace_watched(&watches),
            ["", "cache", "cache/inner"]
                .map(|dir| root.join(dir))
                .into_iter()
                .collect()
        );

        let replacement = user_dir.path().join(".towerignore.tmp");
        fs::write(&replacement, "cache/\n").unwrap();
        fs::rename(&replacement, &user_ignore).unwrap();
        assert!(
            watches
                .update(&WatchEvent::Rename {
                    from: replacement,
                    to: user_ignore.clone(),
                })
                .unwrap()
        );
        assert_eq!(
            workspace_watched(&watches),
            ["", "src"].map(|dir| root.join(dir)).into_iter().collect()
        );

        fs::remove_file(&user_ignore).unwrap();
        assert!(
            watches
                .update(&WatchEvent::Delete(user_ignore.clone()))
                .unwrap()
        );
        assert_eq!(
            workspace_watched(&watches),
            ["", "src", "cache", "cache/inner"]
                .map(|dir| root.join(dir))
                .into_iter()
                .collect()
        );
    }

    #[test]
    fn inotify_follows_user_config_dir_creation_and_replacement() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let workspace = tempfile::tempdir().unwrap();
        let config_base = tempfile::tempdir().unwrap();
        let root = workspace.path();
        for dir in ["src", "cache/inner"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("cache/inner/data.bin"), b"data").unwrap();
        let user_dir = config_base.path().join("tower");
        let user_ignore = user_dir.join(".towerignore");

        let (event_tx, event_rx) = mpsc::channel();
        let watcher = notify::recommended_watcher(move |result| {
            let _ = event_tx.send(result);
        })
        .unwrap();
        let mut watches =
            DirectoryWatches::start_with_user(watcher, root.into(), Some(user_ignore.clone()))
                .unwrap();
        let watched = |watches: &DirectoryWatches| -> HashSet<PathBuf> {
            watches
                .watcher
                .watched_paths()
                .unwrap()
                .into_iter()
                .map(|w| w.path)
                .collect()
        };
        let workspace_watched = |watches: &DirectoryWatches| -> HashSet<PathBuf> {
            watched(watches)
                .into_iter()
                .filter(|path| path.starts_with(root))
                .collect()
        };
        let all_workspace = ["", "src", "cache", "cache/inner"]
            .map(|dir| root.join(dir))
            .into_iter()
            .collect::<HashSet<_>>();

        // The config directory is missing, so its nearest existing ancestor is
        // watched until the directory appears.
        assert_eq!(watches.user_watch_dir.as_deref(), Some(config_base.path()));
        assert!(watched(&watches).contains(config_base.path()));
        assert_eq!(workspace_watched(&watches), all_workspace);

        fs::create_dir_all(&user_dir).unwrap();
        fs::write(&user_ignore, "cache/\n").unwrap();
        assert!(
            watches
                .update(&WatchEvent::Create(user_dir.clone()))
                .unwrap()
        );
        assert_eq!(watches.user_watch_dir.as_deref(), Some(user_dir.as_path()));
        assert!(!watched(&watches).contains(config_base.path()));
        assert_eq!(
            workspace_watched(&watches),
            ["", "src"].map(|dir| root.join(dir)).into_iter().collect()
        );

        // Replace the watched directory at the same pathname before the
        // rename event is processed.
        let moved = config_base.path().join("tower-away");
        fs::rename(&user_dir, &moved).unwrap();
        fs::create_dir_all(&user_dir).unwrap();
        fs::write(&user_ignore, "src/\n").unwrap();
        assert!(
            watches
                .update(&WatchEvent::Rename {
                    from: user_dir.clone(),
                    to: moved,
                })
                .unwrap()
        );
        assert_eq!(watches.user_watch_dir.as_deref(), Some(user_dir.as_path()));
        assert_eq!(
            workspace_watched(&watches),
            ["", "cache", "cache/inner"]
                .map(|dir| root.join(dir))
                .into_iter()
                .collect()
        );

        while event_rx.try_recv().is_ok() {}
        fs::write(&user_ignore, "cache/\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut replacement_watched = false;
        while Instant::now() < deadline {
            match event_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Ok(event)) if event.paths.contains(&user_ignore) => {
                    replacement_watched = true;
                    break;
                }
                Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(
            replacement_watched,
            "edits in the replacement config directory must be observed"
        );

        fs::remove_dir_all(&user_dir).unwrap();
        assert!(
            watches
                .update(&WatchEvent::Delete(user_dir.clone()))
                .unwrap()
        );
        assert_eq!(watches.user_watch_dir.as_deref(), Some(config_base.path()));
        assert_eq!(workspace_watched(&watches), all_workspace);
    }
}
