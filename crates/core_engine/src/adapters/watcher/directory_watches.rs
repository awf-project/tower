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
    user_policy_paths: Vec<PathBuf>,
    user_watch_dirs: HashSet<PathBuf>,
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
            user_policy_paths: Vec::new(),
            user_watch_dirs: HashSet::new(),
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
        }
        // Subscribe to the user ignore first: an edit while `install` walks the
        // workspace must be visible so newly unexcluded subtrees get watched.
        watches.ensure_user_watch()?;
        if mode == RecursiveMode::NonRecursive {
            watches.install(&root)?;
        }
        Ok(watches)
    }

    /// Return whether the index needs a catch-up for files that may have
    /// changed while their parent was unwatched.
    pub(super) fn update(&mut self, event: &WatchEvent) -> Result<bool, WatcherError> {
        let is_inotify = RecommendedWatcher::kind() == WatcherKind::Inotify;
        let user_path = self.user_ignore_path.clone();
        let user_file_changed = self
            .user_policy_paths
            .iter()
            .any(|path| event_mentions_path(event, path));
        let user_ancestor_changed = self
            .user_policy_paths
            .iter()
            .any(|path| event_mentions_ancestor(event, path));
        if user_ancestor_changed {
            // An ancestor watch may now name a replacement directory. Rebind
            // every user watch, including ones whose pathname is unchanged.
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
        if !event_touches_workspace(event, &self.root) || !is_inotify {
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
        let is_inotify = RecommendedWatcher::kind() == WatcherKind::Inotify;
        self.user_policy_paths = self
            .user_ignore_path
            .as_deref()
            .map(user_ignore_chain)
            .unwrap_or_default();
        let desired: HashSet<PathBuf> = self
            .user_policy_paths
            .iter()
            .flat_map(|path| user_watch_directories(path))
            .filter(|dir| {
                !self.registered.contains(dir) && (is_inotify || !dir.starts_with(&self.root))
            })
            .collect();
        let stale: Vec<_> = self.user_watch_dirs.difference(&desired).cloned().collect();
        for dir in stale {
            self.user_watch_dirs.remove(&dir);
            if dir != self.root
                && !self.registered.contains(&dir)
                && (is_inotify || !dir.starts_with(&self.root))
            {
                let _ = self.watcher.unwatch(&dir);
            }
        }
        for dir in desired {
            if self.user_watch_dirs.contains(&dir) {
                continue;
            }
            match self.watcher.watch(&dir, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    self.user_watch_dirs.insert(dir);
                }
                Err(error) => {
                    eprintln!(
                        "tower: warning: could not watch {} for the user .towerignore: {error}",
                        dir.display()
                    );
                }
            }
        }
        Ok(())
    }

    fn release_user_watch(&mut self) {
        let is_inotify = RecommendedWatcher::kind() == WatcherKind::Inotify;
        for dir in std::mem::take(&mut self.user_watch_dirs) {
            if dir != self.root
                && !self.registered.contains(&dir)
                && (is_inotify || !dir.starts_with(&self.root))
            {
                let _ = self.watcher.unwatch(&dir);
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
                let path = entry.into_path();
                if self.user_watch_dirs.remove(&path) {
                    // The directory already has a user watch; hand that kernel
                    // watch over to workspace subscription tracking.
                    self.registered.insert(path);
                    continue;
                }
                match self.watcher.watch(&path, RecursiveMode::NonRecursive) {
                    Ok(()) => {
                        self.registered.insert(path);
                    }
                    Err(error)
                        if path != self.root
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

fn event_touches_workspace(event: &WatchEvent, root: &Path) -> bool {
    match event {
        WatchEvent::Create(path) | WatchEvent::Modify(path) | WatchEvent::Delete(path) => {
            path.starts_with(root)
        }
        WatchEvent::Rename { from, to } => from.starts_with(root) || to.starts_with(root),
    }
}

/// The user file, every symlink hop it names, and the canonical final target.
/// Watching each hop catches replacements that retarget later edits.
fn user_ignore_chain(user_path: &Path) -> Vec<PathBuf> {
    let mut paths = vec![user_path.to_path_buf()];
    let mut seen = HashSet::from([user_path.to_path_buf()]);
    let mut current = user_path.to_path_buf();
    while paths.len() < 40 {
        let Ok(metadata) = std::fs::symlink_metadata(&current) else {
            break;
        };
        if !metadata.file_type().is_symlink() {
            break;
        }
        let Ok(link) = std::fs::read_link(&current) else {
            break;
        };
        let Some(parent) = current.parent() else {
            break;
        };
        let next = if link.is_absolute() {
            link
        } else {
            parent.join(link)
        };
        if !seen.insert(next.clone()) {
            break;
        }
        paths.push(next.clone());
        current = next;
    }
    if let Some(last) = paths.last() {
        let canonical = std::fs::canonicalize(last).unwrap_or_else(|_| {
            let parent = last
                .parent()
                .and_then(|parent| std::fs::canonicalize(parent).ok());
            match (parent, last.file_name()) {
                (Some(parent), Some(name)) => parent.join(name),
                _ => last.clone(),
            }
        });
        if seen.insert(canonical.clone()) {
            paths.push(canonical);
        }
    }
    paths
}

/// Existing ancestors of the user file, excluding filesystem root. Watching
/// each one keeps ancestor replacements observable after the config tree exists.
fn user_watch_directories(user_path: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut candidate = user_path.parent();
    while let Some(dir) = candidate {
        if dir.parent().is_none() {
            break;
        }
        if dir.is_dir() {
            dirs.push(dir.to_path_buf());
        }
        candidate = dir.parent();
    }
    dirs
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
    use crate::adapters::watcher::notify_watcher::raw_to_watch_events;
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

        // The config directory is missing, so its existing ancestors are
        // watched until the directory appears.
        assert!(watches.user_watch_dirs.contains(config_base.path()));
        assert!(watched(&watches).contains(config_base.path()));
        assert_eq!(workspace_watched(&watches), all_workspace);

        fs::create_dir_all(&user_dir).unwrap();
        fs::write(&user_ignore, "cache/\n").unwrap();
        assert!(
            watches
                .update(&WatchEvent::Create(user_dir.clone()))
                .unwrap()
        );
        assert!(watches.user_watch_dirs.contains(&user_dir));
        assert!(watches.user_watch_dirs.contains(config_base.path()));
        assert!(watched(&watches).contains(user_dir.as_path()));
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
        assert!(watches.user_watch_dirs.contains(&user_dir));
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
        assert!(!watches.user_watch_dirs.contains(&user_dir));
        assert!(watches.user_watch_dirs.contains(config_base.path()));
        assert_eq!(workspace_watched(&watches), all_workspace);
    }

    #[test]
    fn inotify_rebinds_user_watch_when_config_ancestor_is_replaced() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let workspace = tempfile::tempdir().unwrap();
        let config_root = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let root_buf = root.to_path_buf();
        for dir in ["src", "cache/inner"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("cache/inner/data.bin"), b"data").unwrap();
        let config_base = config_root.path().join(".config");
        let user_dir = config_base.join("tower");
        fs::create_dir_all(&user_dir).unwrap();
        let user_ignore = user_dir.join(".towerignore");
        fs::write(&user_ignore, "cache/\n").unwrap();

        let (event_tx, event_rx) = mpsc::channel();
        let watcher = notify::recommended_watcher(move |result| {
            let _ = event_tx.send(result);
        })
        .unwrap();
        let mut watches =
            DirectoryWatches::start_with_user(watcher, root_buf.clone(), Some(user_ignore.clone()))
                .unwrap();
        let workspace_watched = |watches: &DirectoryWatches| -> HashSet<PathBuf> {
            watches
                .watcher
                .watched_paths()
                .unwrap()
                .into_iter()
                .map(|watch| watch.path)
                .filter(|path| path.starts_with(root))
                .collect()
        };
        let expected_cache_excluded: HashSet<_> =
            ["", "src"].map(|dir| root.join(dir)).into_iter().collect();
        let expected_src_excluded: HashSet<_> = ["", "cache", "cache/inner"]
            .map(|dir| root.join(dir))
            .into_iter()
            .collect();
        assert_eq!(workspace_watched(&watches), expected_cache_excluded);
        assert!(watches.user_watch_dirs.contains(&user_dir));
        assert!(watches.user_watch_dirs.contains(&config_base));
        while event_rx.try_recv().is_ok() {}

        // Replace the ancestor of the watched user config directory while the
        // watcher is running, then feed the real filesystem events through it.
        let moved = config_root.path().join(".config-away");
        fs::rename(&config_base, &moved).unwrap();
        fs::create_dir_all(&user_dir).unwrap();
        fs::write(&user_ignore, "src/\n").unwrap();

        let pump = |watches: &mut DirectoryWatches, expected: &HashSet<PathBuf>| -> bool {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if workspace_watched(watches) == *expected {
                    return true;
                }
                let wait = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(200));
                match event_rx.recv_timeout(wait) {
                    Ok(Ok(raw)) => {
                        for event in raw_to_watch_events(raw, &root_buf) {
                            watches.update(&event).unwrap();
                        }
                    }
                    Ok(Err(_)) => {}
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            workspace_watched(watches) == *expected
        };

        assert!(
            pump(&mut watches, &expected_src_excluded),
            "replacing an ancestor must refresh workspace watches: {:?}",
            workspace_watched(&watches)
        );
        assert!(watches.user_watch_dirs.contains(&user_dir));
        assert!(watches.user_watch_dirs.contains(&config_base));

        fs::write(&user_ignore, "cache/\n").unwrap();
        assert!(
            pump(&mut watches, &expected_cache_excluded),
            "edits in the replacement user config must be observed: {:?}",
            workspace_watched(&watches)
        );
    }

    #[test]
    fn inotify_follows_symlinked_user_ignore_target_and_swap() {
        use std::os::unix::fs::symlink;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let workspace = tempfile::tempdir().unwrap();
        let config_root = tempfile::tempdir().unwrap();
        let target_one_dir = tempfile::tempdir().unwrap();
        let target_two_dir = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let root_buf = root.to_path_buf();
        for dir in ["src", "cache/inner"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("cache/inner/data.bin"), b"data").unwrap();
        let user_dir = config_root.path().join("tower");
        fs::create_dir_all(&user_dir).unwrap();
        let user_ignore = user_dir.join(".towerignore");
        let target_one = target_one_dir.path().join("one.ignore");
        let target_two = target_two_dir.path().join("two.ignore");
        fs::write(&target_one, "cache/\n").unwrap();
        symlink(&target_one, &user_ignore).unwrap();

        let (event_tx, event_rx) = mpsc::channel();
        let watcher = notify::recommended_watcher(move |result| {
            let _ = event_tx.send(result);
        })
        .unwrap();
        let mut watches =
            DirectoryWatches::start_with_user(watcher, root_buf.clone(), Some(user_ignore.clone()))
                .unwrap();
        let workspace_watched = |watches: &DirectoryWatches| -> HashSet<PathBuf> {
            watches
                .watcher
                .watched_paths()
                .unwrap()
                .into_iter()
                .map(|watch| watch.path)
                .filter(|path| path.starts_with(root))
                .collect()
        };
        let expected_cache_excluded: HashSet<_> =
            ["", "src"].map(|dir| root.join(dir)).into_iter().collect();
        let expected_src_excluded: HashSet<_> = ["", "cache", "cache/inner"]
            .map(|dir| root.join(dir))
            .into_iter()
            .collect();
        assert_eq!(workspace_watched(&watches), expected_cache_excluded);
        assert!(watches.user_watch_dirs.contains(target_one_dir.path()));
        assert!(!watches.user_watch_dirs.contains(target_two_dir.path()));
        while event_rx.try_recv().is_ok() {}

        let pump = |watches: &mut DirectoryWatches, expected: &HashSet<PathBuf>| -> bool {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if workspace_watched(watches) == *expected {
                    return true;
                }
                let wait = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(200));
                match event_rx.recv_timeout(wait) {
                    Ok(Ok(raw)) => {
                        for event in raw_to_watch_events(raw, &root_buf) {
                            watches.update(&event).unwrap();
                        }
                    }
                    Ok(Err(_)) => {}
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            workspace_watched(watches) == *expected
        };

        fs::write(&target_one, "src/\n").unwrap();
        assert!(
            pump(&mut watches, &expected_src_excluded),
            "edits to the symlink target must refresh workspace watches: {:?}",
            workspace_watched(&watches)
        );

        fs::write(&target_two, "cache/\n").unwrap();
        let replacement = user_dir.join(".towerignore.tmp");
        symlink(&target_two, &replacement).unwrap();
        fs::rename(&replacement, &user_ignore).unwrap();
        assert!(
            pump(&mut watches, &expected_cache_excluded),
            "swapping the symlink must switch to the new target: {:?}",
            workspace_watched(&watches)
        );
        assert!(watches.user_watch_dirs.contains(target_two_dir.path()));
        assert!(!watches.user_watch_dirs.contains(target_one_dir.path()));

        fs::write(&target_two, "src/\n").unwrap();
        assert!(
            pump(&mut watches, &expected_src_excluded),
            "edits to the replacement symlink target must be observed: {:?}",
            workspace_watched(&watches)
        );
    }

    #[test]
    fn inotify_follows_symlink_chain_when_an_intermediate_link_is_swapped() {
        use std::os::unix::fs::symlink;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let workspace = tempfile::tempdir().unwrap();
        let config_root = tempfile::tempdir().unwrap();
        let target_one_dir = tempfile::tempdir().unwrap();
        let target_two_dir = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let root_buf = root.to_path_buf();
        for dir in ["src", "cache/inner"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("cache/inner/data.bin"), b"data").unwrap();
        let user_dir = config_root.path().join("tower");
        fs::create_dir_all(&user_dir).unwrap();
        let user_ignore = user_dir.join(".towerignore");
        let hop = config_root.path().join("active-ignore");
        let target_one = target_one_dir.path().join("one.ignore");
        let target_two = target_two_dir.path().join("two.ignore");
        fs::write(&target_one, "cache/\n").unwrap();
        fs::write(&target_two, "cache/\n").unwrap();
        symlink(&target_one, &hop).unwrap();
        symlink(&hop, &user_ignore).unwrap();

        let (event_tx, event_rx) = mpsc::channel();
        let watcher = notify::recommended_watcher(move |result| {
            let _ = event_tx.send(result);
        })
        .unwrap();
        let mut watches =
            DirectoryWatches::start_with_user(watcher, root_buf.clone(), Some(user_ignore.clone()))
                .unwrap();
        let workspace_watched = |watches: &DirectoryWatches| -> HashSet<PathBuf> {
            watches
                .watcher
                .watched_paths()
                .unwrap()
                .into_iter()
                .map(|watch| watch.path)
                .filter(|path| path.starts_with(root))
                .collect()
        };
        let expected_cache_excluded: HashSet<_> =
            ["", "src"].map(|dir| root.join(dir)).into_iter().collect();
        let expected_src_excluded: HashSet<_> = ["", "cache", "cache/inner"]
            .map(|dir| root.join(dir))
            .into_iter()
            .collect();
        assert_eq!(workspace_watched(&watches), expected_cache_excluded);
        assert!(watches.user_watch_dirs.contains(config_root.path()));
        assert!(watches.user_watch_dirs.contains(target_one_dir.path()));
        while event_rx.try_recv().is_ok() {}

        let pump = |watches: &mut DirectoryWatches, expected: &HashSet<PathBuf>| -> bool {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if workspace_watched(watches) == *expected {
                    return true;
                }
                let wait = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(200));
                match event_rx.recv_timeout(wait) {
                    Ok(Ok(raw)) => {
                        for event in raw_to_watch_events(raw, &root_buf) {
                            watches.update(&event).unwrap();
                        }
                    }
                    Ok(Err(_)) => {}
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            workspace_watched(watches) == *expected
        };

        fs::write(&target_one, "src/\n").unwrap();
        assert!(
            pump(&mut watches, &expected_src_excluded),
            "edits through a symlink chain must be observed: {:?}",
            workspace_watched(&watches)
        );

        let replacement = config_root.path().join("active-ignore.tmp");
        symlink(&target_two, &replacement).unwrap();
        fs::rename(&replacement, &hop).unwrap();
        assert!(
            pump(&mut watches, &expected_cache_excluded),
            "swapping an intermediate link must switch targets: {:?}",
            workspace_watched(&watches)
        );
        assert!(watches.user_watch_dirs.contains(target_two_dir.path()));
        assert!(!watches.user_watch_dirs.contains(target_one_dir.path()));

        fs::write(&target_two, "src/\n").unwrap();
        assert!(
            pump(&mut watches, &expected_src_excluded),
            "edits to the new chain target must be observed: {:?}",
            workspace_watched(&watches)
        );
    }
}
