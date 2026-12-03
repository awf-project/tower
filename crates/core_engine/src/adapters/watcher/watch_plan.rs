//! Which directories the OS watcher registers, and in which mode.
//!
//! Decision: on backends that spend one kernel resource per watched directory
//! (inotify) or per watched entry (kqueue), register only the directories the
//! scan walker descends into, instead of one recursive watch on the workspace
//! root.
//! Why: a recursive root watch also descends into every directory that
//! `.towerignore` excludes (dependency trees, build output, container volumes).
//! On a large workspace that exhausts the per-user watch limit, and the daemon
//! fails to start although none of those paths is ever indexed.
//! Trade-off: a directory whose subtree contains no excluded directory still
//! gets a single recursive watch, so the backend keeps tracking renames and new
//! subdirectories inside it. Only directories that contain an excluded
//! directory are watched non-recursively; the watcher worker registers the
//! directories that later appear directly under them. A directory that a
//! `.towerignore` edit re-includes while the daemon runs is watched from the
//! next start.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use notify::RecursiveMode;

use crate::adapters::fs::WorkspacePathExclusion;

/// One OS watch to register.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedWatch {
    pub(crate) path: PathBuf,
    pub(crate) mode: RecursiveMode,
}

/// Plan the watches covering `top` and every directory beneath it that the
/// scan walker descends into.
///
/// The first entry is always `top`. A directory is watched recursively when
/// none of the directories beneath it is excluded; otherwise it is watched
/// non-recursively and its included children are planned in turn.
pub(crate) fn plan_watches(top: &Path) -> Vec<PlannedWatch> {
    // The walker yields a directory before anything beneath it.
    let included: Vec<PathBuf> = WorkspacePathExclusion::walker(top)
        .flatten()
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_dir()))
        .map(ignore::DirEntry::into_path)
        .collect();
    let included_set: HashSet<&Path> = included.iter().map(PathBuf::as_path).collect();

    // Children are visited before their parent, so each lookup is settled.
    let mut self_contained: HashMap<&Path, bool> = HashMap::with_capacity(included.len());
    for directory in included.iter().rev() {
        let contained = child_directories(directory).is_some_and(|children| {
            children.iter().all(|child| {
                included_set.contains(child.as_path())
                    && self_contained
                        .get(child.as_path())
                        .copied()
                        .unwrap_or(false)
            })
        });
        self_contained.insert(directory.as_path(), contained);
    }

    let mut partial: HashSet<&Path> = HashSet::new();
    let mut planned = Vec::new();
    for directory in &included {
        let uncovered = directory == top
            || directory
                .parent()
                .is_some_and(|parent| partial.contains(parent));
        if !uncovered {
            // An ancestor's recursive watch already covers it, or an ancestor
            // could not be planned.
            continue;
        }
        let mode = if self_contained[directory.as_path()] {
            RecursiveMode::Recursive
        } else {
            partial.insert(directory.as_path());
            RecursiveMode::NonRecursive
        };
        planned.push(PlannedWatch {
            path: directory.clone(),
            mode,
        });
    }
    planned
}

/// The files beneath `top` that the scan walker would index.
pub(crate) fn included_files(top: &Path) -> Vec<PathBuf> {
    WorkspacePathExclusion::walker(top)
        .flatten()
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .map(ignore::DirEntry::into_path)
        .collect()
}

/// Direct subdirectories of `directory`, symbolic links excluded.
/// `None` when the directory cannot be listed.
fn child_directories(directory: &Path) -> Option<Vec<PathBuf>> {
    let entries = std::fs::read_dir(directory).ok()?;
    let mut children = Vec::new();
    for entry in entries {
        let entry = entry.ok()?;
        if entry.file_type().ok()?.is_dir() {
            children.push(entry.path());
        }
    }
    Some(children)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use notify::RecursiveMode::{NonRecursive, Recursive};
    use tempfile::TempDir;

    use super::*;

    fn tree(directories: &[&str], towerignore: &str) -> TempDir {
        let root = TempDir::new().unwrap();
        for directory in directories {
            fs::create_dir_all(root.path().join(directory)).unwrap();
        }
        fs::write(root.path().join(".towerignore"), towerignore).unwrap();
        root
    }

    fn planned(root: &TempDir, top: &str) -> Vec<(String, RecursiveMode)> {
        let mut watches = plan_watches(&root.path().join(top))
            .into_iter()
            .map(|watch| {
                let relative = watch
                    .path
                    .strip_prefix(root.path())
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                (relative, watch.mode)
            })
            .collect::<Vec<_>>();
        // Sibling order follows the directory listing; the plan is a set.
        watches.sort_by(|left, right| left.0.cmp(&right.0));
        watches
    }

    #[test]
    fn a_tree_without_exclusions_is_one_recursive_watch() {
        let root = tree(&["src/domain", "docs"], "");
        // `.towerignore` itself is a file: it does not split the root watch.
        assert_eq!(planned(&root, ""), vec![(String::new(), Recursive)]);
    }

    #[test]
    fn excluded_directories_are_never_watched() {
        let root = tree(
            &[
                "src/domain",
                "app/node_modules/pkg/lib",
                "app/components",
                "storage/db",
            ],
            "node_modules/\nstorage/\n",
        );
        assert_eq!(
            planned(&root, ""),
            vec![
                (String::new(), NonRecursive),
                ("app".to_owned(), NonRecursive),
                ("app/components".to_owned(), Recursive),
                ("src".to_owned(), Recursive),
            ]
        );
    }

    #[test]
    fn hidden_directories_split_the_watch_like_ignored_ones() {
        let root = tree(&["src/.cache/blobs", "src/lib"], "");
        assert_eq!(
            planned(&root, ""),
            vec![
                (String::new(), NonRecursive),
                ("src".to_owned(), NonRecursive),
                ("src/lib".to_owned(), Recursive),
            ]
        );
    }

    #[test]
    fn a_subtree_plan_honors_ancestor_towerignore_rules() {
        let root = tree(&["pkg/build/out", "pkg/src"], "build/\n");
        assert_eq!(
            planned(&root, "pkg"),
            vec![
                ("pkg".to_owned(), NonRecursive),
                ("pkg/src".to_owned(), Recursive),
            ]
        );
    }

    #[test]
    fn included_files_skip_excluded_and_hidden_paths() {
        let root = tree(&["pkg/build", "pkg/.cache", "pkg/src"], "build/\n");
        fs::write(root.path().join("pkg/src/lib.rs"), "").unwrap();
        fs::write(root.path().join("pkg/build/out.rs"), "").unwrap();
        fs::write(root.path().join("pkg/.cache/blob"), "").unwrap();
        assert_eq!(
            included_files(&root.path().join("pkg")),
            vec![root.path().join("pkg/src/lib.rs")]
        );
    }
}
