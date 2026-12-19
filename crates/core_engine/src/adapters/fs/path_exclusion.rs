use std::path::{Component, Path, PathBuf};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::{Match, Walk, WalkBuilder};

use crate::adapters::config::user_towerignore_path;
use crate::domain::RelativePath;
use crate::domain::mutation::is_tmp_artifact;
use crate::ports::{
    PathExclusionDecision, PathExclusionError, PathExclusionPort, PathExclusionReason,
};

pub const TOWERIGNORE_FILE_NAME: &str = ".towerignore";

pub struct WorkspacePathExclusion {
    root: PathBuf,
    user_ignore_path: Option<PathBuf>,
}

impl WorkspacePathExclusion {
    pub fn new(root: PathBuf) -> Result<Self, PathExclusionError> {
        Self::new_with_user(root, user_towerignore_path().as_deref())
    }

    /// [`new`] with the user-level ignore file supplied by the caller. `None`
    /// reads no user file, so a test never observes the developer's own rules.
    pub fn new_with_user(
        root: PathBuf,
        user_ignore_path: Option<&Path>,
    ) -> Result<Self, PathExclusionError> {
        let root = root
            .canonicalize()
            .map_err(|_| PathExclusionError::PolicyEvaluation)?;
        if !root.is_dir() {
            return Err(PathExclusionError::PolicyEvaluation);
        }
        if let Some(path) = user_ignore_path.filter(|path| path.is_file()) {
            build_gitignore(&root, path)?;
        }
        Ok(Self {
            root,
            user_ignore_path: user_ignore_path.map(Path::to_path_buf),
        })
    }

    pub(crate) fn walker(root: &Path) -> Walk {
        Self::walk_builder(root).build()
    }

    pub(crate) fn walk_builder(root: &Path) -> WalkBuilder {
        Self::walk_builder_with_user(root, user_towerignore_path().as_deref())
    }

    pub(crate) fn walk_builder_with_user(
        root: &Path,
        user_ignore_path: Option<&Path>,
    ) -> WalkBuilder {
        let mut builder = WalkBuilder::new(root);
        builder
            .current_dir(root)
            .follow_links(false)
            .require_git(false)
            .git_ignore(false)
            .git_exclude(false)
            .git_global(false)
            .add_custom_ignore_filename(TOWERIGNORE_FILE_NAME)
            .hidden(true);
        if let Some(path) = user_ignore_path.filter(|path| path.is_file()) {
            // `add_ignore` keeps the valid rules of a partially malformed file;
            // validate first so a bad user file is skipped as a whole.
            match build_gitignore(root, path) {
                Ok(_) => {
                    if let Some(error) = builder.add_ignore(path) {
                        eprintln!("tower: warning: could not read {}: {error}", path.display());
                    }
                }
                Err(_) => eprintln!(
                    "tower: warning: ignoring malformed ignore file {}",
                    path.display()
                ),
            }
        }
        builder
    }

    fn validate_containment(&self, path: &RelativePath) -> Result<PathBuf, PathExclusionError> {
        let relative = Path::new(path.as_str());
        for component in relative.components() {
            match component {
                Component::Normal(_) => {}
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(PathExclusionError::OutsideWorkspace);
                }
            }
        }

        let candidate = self.root.join(relative);
        let mut existing = candidate.as_path();
        while !existing.exists() {
            existing = existing
                .parent()
                .ok_or(PathExclusionError::OutsideWorkspace)?;
        }
        let canonical_existing = existing
            .canonicalize()
            .map_err(|_| PathExclusionError::PolicyEvaluation)?;
        if !canonical_existing.starts_with(&self.root) {
            return Err(PathExclusionError::SymlinkEscape);
        }
        Ok(candidate)
    }

    fn ignore_match(
        &self,
        candidate: &Path,
        is_dir: bool,
        user_ignore: Option<&Gitignore>,
    ) -> Result<Match<()>, PathExclusionError> {
        let relative_parent = candidate
            .parent()
            .and_then(|parent| parent.strip_prefix(&self.root).ok())
            .ok_or(PathExclusionError::OutsideWorkspace)?;

        let mut directory = self.root.clone();
        let mut result = match user_ignore {
            Some(matcher) => match_gitignore(matcher, candidate, is_dir),
            None => Match::None,
        };
        result = match_ignore_file(&directory, candidate, is_dir, result)?;
        for component in relative_parent.components() {
            directory.push(component);
            result = match_ignore_file(&directory, candidate, is_dir, result)?;
        }
        Ok(result)
    }
}

fn build_gitignore(directory: &Path, path: &Path) -> Result<Gitignore, PathExclusionError> {
    let mut builder = GitignoreBuilder::new(directory);
    if builder.add(path).is_some() {
        return Err(PathExclusionError::PolicyEvaluation);
    }
    builder
        .build()
        .map_err(|_| PathExclusionError::PolicyEvaluation)
}

fn match_gitignore(matcher: &Gitignore, candidate: &Path, is_dir: bool) -> Match<()> {
    match matcher.matched_path_or_any_parents(candidate, is_dir) {
        Match::None => Match::None,
        matched => matched.map(|_| ()),
    }
}

fn match_ignore_file(
    directory: &Path,
    candidate: &Path,
    is_dir: bool,
    previous: Match<()>,
) -> Result<Match<()>, PathExclusionError> {
    let ignore_file = directory.join(TOWERIGNORE_FILE_NAME);
    if !ignore_file.is_file() {
        return Ok(previous);
    }
    let matcher = build_gitignore(directory, &ignore_file)?;
    Ok(match match_gitignore(&matcher, candidate, is_dir) {
        Match::None => previous,
        matched => matched,
    })
}

impl PathExclusionPort for WorkspacePathExclusion {
    fn classify(&self, path: &RelativePath) -> Result<PathExclusionDecision, PathExclusionError> {
        let candidate = self.validate_containment(path)?;
        let components: Vec<_> = path.as_str().split('/').collect();

        if components.contains(&".git") {
            return Ok(PathExclusionDecision::Excluded(
                PathExclusionReason::GitMetadata,
            ));
        }
        if is_tmp_artifact(path) {
            let reason = if path.as_str().ends_with(".tmp_write") {
                PathExclusionReason::AtomicWriteArtifact
            } else {
                PathExclusionReason::FormatterTemporary
            };
            return Ok(PathExclusionDecision::Excluded(reason));
        }
        if components
            .iter()
            .any(|component| component.starts_with('.') && *component != ".")
        {
            return Ok(PathExclusionDecision::Excluded(PathExclusionReason::Hidden));
        }
        let relative_parent = candidate
            .parent()
            .and_then(|parent| parent.strip_prefix(&self.root).ok())
            .ok_or(PathExclusionError::OutsideWorkspace)?;
        // Reread the user file per classification: the watcher outlives edits
        // to it, and walks already read the file fresh.
        let user_ignore = match &self.user_ignore_path {
            Some(path) if path.is_file() => Some(build_gitignore(&self.root, path)?),
            _ => None,
        };
        let mut ancestor = self.root.clone();
        for component in relative_parent.components() {
            ancestor.push(component);
            if self
                .ignore_match(&ancestor, true, user_ignore.as_ref())?
                .is_ignore()
            {
                return Ok(PathExclusionDecision::Excluded(
                    PathExclusionReason::IgnoreRule,
                ));
            }
        }
        if self
            .ignore_match(&candidate, false, user_ignore.as_ref())?
            .is_ignore()
        {
            return Ok(PathExclusionDecision::Excluded(
                PathExclusionReason::IgnoreRule,
            ));
        }
        Ok(PathExclusionDecision::Allowed)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    use tempfile::TempDir;

    use super::WorkspacePathExclusion;
    use crate::domain::RelativePath;
    use crate::ports::{
        PathExclusionDecision, PathExclusionError, PathExclusionPort, PathExclusionReason,
    };
    use crate::test_support::{PathExclusionFixture, path_exclusion_contract};

    fn materialize_fixture(root: &Path, fixture: PathExclusionFixture) {
        for directory in fixture.directories {
            fs::create_dir_all(root.join(directory.as_str())).unwrap();
        }
        for (path, content) in fixture.files {
            let path = root.join(path.as_str());
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, content).unwrap();
        }
    }

    #[test]
    fn workspace_path_exclusion_is_public_and_implements_the_port() {
        fn assert_port<T: PathExclusionPort>() {}

        assert_port::<crate::adapters::fs::WorkspacePathExclusion>();
        let root = TempDir::new().unwrap();
        let adapter =
            crate::adapters::fs::WorkspacePathExclusion::new(root.path().to_path_buf()).unwrap();
        assert_eq!(
            adapter.classify(&RelativePath::new("src/lib.rs")),
            Ok(PathExclusionDecision::Allowed)
        );
    }

    #[test]
    fn constructor_canonicalizes_the_root_and_errors_do_not_disclose_it() {
        const CAPTURE_LOGS_ENV: &str = "TOWER_PATH_EXCLUSION_CAPTURE_LOGS";
        const ROOT_ENV: &str = "TOWER_PATH_EXCLUSION_ROOT";
        const CONFIGURED_ROOT_ENV: &str = "TOWER_PATH_EXCLUSION_CONFIGURED_ROOT";
        const SYMLINK_TARGET_ENV: &str = "TOWER_PATH_EXCLUSION_SYMLINK_TARGET";

        if std::env::var_os(CAPTURE_LOGS_ENV).is_some() {
            let root = std::path::PathBuf::from(std::env::var_os(ROOT_ENV).unwrap());
            let configured_root =
                std::path::PathBuf::from(std::env::var_os(CONFIGURED_ROOT_ENV).unwrap());
            let adapter = WorkspacePathExclusion::new(configured_root.clone()).unwrap();
            #[cfg(unix)]
            fs::remove_file(configured_root).unwrap();

            assert_eq!(
                adapter.classify(&RelativePath::new("src/lib.rs")),
                Ok(PathExclusionDecision::Allowed)
            );
            assert_eq!(
                adapter.classify(&RelativePath::new("../outside.rs")),
                Err(PathExclusionError::OutsideWorkspace)
            );
            assert_eq!(
                adapter.classify(&RelativePath::new("missing/ancestor/new.rs")),
                Ok(PathExclusionDecision::Allowed)
            );
            #[cfg(unix)]
            assert_eq!(
                adapter.classify(&RelativePath::new("linked/secret.rs")),
                Err(PathExclusionError::SymlinkEscape)
            );

            // Keep the materialized paths alive for the complete adapter exercise.
            let _ = root;
            return;
        }

        let container = TempDir::new().unwrap();
        let root = container.path().join("workspace");
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), b"fixture").unwrap();

        let symlink_target = container.path().join("external-secret-target");
        fs::create_dir(&symlink_target).unwrap();
        fs::write(symlink_target.join("secret.rs"), b"secret").unwrap();

        #[cfg(unix)]
        let configured_root = {
            use std::os::unix::fs::symlink;

            let alias = container.path().join("workspace-alias");
            symlink(&root, &alias).unwrap();
            alias
        };
        #[cfg(not(unix))]
        let configured_root = root.clone();

        #[cfg(unix)]
        std::os::unix::fs::symlink(&symlink_target, root.join("linked")).unwrap();

        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "adapters::fs::path_exclusion::tests::constructor_canonicalizes_the_root_and_errors_do_not_disclose_it",
                "--nocapture",
            ])
            .env(CAPTURE_LOGS_ENV, "1")
            .env(ROOT_ENV, &root)
            .env(CONFIGURED_ROOT_ENV, &configured_root)
            .env(SYMLINK_TARGET_ENV, &symlink_target)
            .output()
            .unwrap();

        assert!(output.status.success());
        let captured_output = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!captured_output.contains(&fs::canonicalize(&root).unwrap().display().to_string()));
        assert!(!captured_output.contains(&symlink_target.display().to_string()));
    }

    #[test]
    fn workspace_path_exclusion_passes_the_complete_shared_contract() {
        let root = TempDir::new().unwrap();
        path_exclusion_contract(|fixture| {
            materialize_fixture(root.path(), fixture);
            Box::new(WorkspacePathExclusion::new(root.path().to_path_buf()).unwrap())
        });
    }

    #[cfg(unix)]
    #[test]
    fn workspace_path_exclusion_rejects_a_source_symlink_escape() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        fs::write(outside.path().join("secret.rs"), b"secret").unwrap();
        symlink(outside.path(), root.path().join("linked")).unwrap();
        let adapter = WorkspacePathExclusion::new(root.path().to_path_buf()).unwrap();

        assert_eq!(
            adapter.classify(&RelativePath::new("linked/secret.rs")),
            Err(PathExclusionError::SymlinkEscape)
        );
    }

    fn walked_files(root: &Path, user_ignore: Option<&Path>) -> Vec<String> {
        let mut files: Vec<String> =
            WorkspacePathExclusion::walk_builder_with_user(root, user_ignore)
                .build()
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry
                        .file_type()
                        .is_some_and(|file_type| file_type.is_file())
                })
                .filter_map(|entry| {
                    entry
                        .path()
                        .strip_prefix(root)
                        .ok()
                        .map(|path| path.to_string_lossy().replace('\\', "/"))
                })
                .collect();
        files.sort();
        files
    }

    #[test]
    fn user_ignore_excludes_matching_files_in_classification_and_walks() {
        let root = TempDir::new().unwrap();
        let user_dir = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("src")).unwrap();
        fs::write(root.path().join("src/main.rs"), b"fn main() {}").unwrap();
        fs::create_dir_all(root.path().join("node_modules/pkg")).unwrap();
        fs::write(root.path().join("node_modules/pkg/index.js"), b"export {}").unwrap();
        fs::write(root.path().join("debug.log"), b"log").unwrap();
        let user_ignore = user_dir.path().join(".towerignore");
        fs::write(&user_ignore, "node_modules/\n*.log\n").unwrap();

        let adapter =
            WorkspacePathExclusion::new_with_user(root.path().to_path_buf(), Some(&user_ignore))
                .unwrap();
        assert_eq!(
            adapter.classify(&RelativePath::new("src/main.rs")),
            Ok(PathExclusionDecision::Allowed)
        );
        for excluded in ["node_modules/pkg/index.js", "debug.log"] {
            assert_eq!(
                adapter.classify(&RelativePath::new(excluded)),
                Ok(PathExclusionDecision::Excluded(
                    PathExclusionReason::IgnoreRule
                ))
            );
        }
        assert_eq!(
            walked_files(root.path(), Some(&user_ignore)),
            vec!["src/main.rs".to_owned()]
        );
    }

    #[test]
    fn workspace_ignore_overrides_user_ignore_including_negation() {
        let root = TempDir::new().unwrap();
        let user_dir = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("node_modules/pkg")).unwrap();
        fs::write(root.path().join("node_modules/pkg/index.js"), b"export {}").unwrap();
        fs::write(root.path().join("keep.log"), b"keep").unwrap();
        fs::write(root.path().join("drop.log"), b"drop").unwrap();
        let user_ignore = user_dir.path().join(".towerignore");
        fs::write(&user_ignore, "node_modules/\n*.log\n").unwrap();
        fs::write(
            root.path().join(".towerignore"),
            "!node_modules/\n!keep.log\n",
        )
        .unwrap();

        let adapter =
            WorkspacePathExclusion::new_with_user(root.path().to_path_buf(), Some(&user_ignore))
                .unwrap();
        assert_eq!(
            adapter.classify(&RelativePath::new("keep.log")),
            Ok(PathExclusionDecision::Allowed)
        );
        assert_eq!(
            adapter.classify(&RelativePath::new("node_modules/pkg/index.js")),
            Ok(PathExclusionDecision::Allowed)
        );
        assert_eq!(
            adapter.classify(&RelativePath::new("drop.log")),
            Ok(PathExclusionDecision::Excluded(
                PathExclusionReason::IgnoreRule
            ))
        );
        assert_eq!(
            walked_files(root.path(), Some(&user_ignore)),
            vec![
                "keep.log".to_owned(),
                "node_modules/pkg/index.js".to_owned()
            ]
        );
    }

    #[test]
    fn user_ignore_reloads_after_edits_and_when_the_file_appears() {
        let root = TempDir::new().unwrap();
        let user_dir = TempDir::new().unwrap();
        fs::write(root.path().join("debug.log"), b"log").unwrap();
        let user_ignore = user_dir.path().join(".towerignore");

        let adapter =
            WorkspacePathExclusion::new_with_user(root.path().to_path_buf(), Some(&user_ignore))
                .unwrap();
        assert_eq!(
            adapter.classify(&RelativePath::new("debug.log")),
            Ok(PathExclusionDecision::Allowed)
        );

        fs::write(&user_ignore, "*.log\n").unwrap();
        assert_eq!(
            adapter.classify(&RelativePath::new("debug.log")),
            Ok(PathExclusionDecision::Excluded(
                PathExclusionReason::IgnoreRule
            ))
        );

        fs::write(&user_ignore, "!*.log\n").unwrap();
        assert_eq!(
            adapter.classify(&RelativePath::new("debug.log")),
            Ok(PathExclusionDecision::Allowed)
        );

        fs::write(&user_ignore, "*.log\n[z-a]\n").unwrap();
        assert_eq!(
            adapter.classify(&RelativePath::new("debug.log")),
            Err(PathExclusionError::PolicyEvaluation)
        );
    }

    #[test]
    fn malformed_user_ignore_is_skipped_by_walks() {
        let root = TempDir::new().unwrap();
        let user_dir = TempDir::new().unwrap();
        fs::write(root.path().join("debug.log"), b"log").unwrap();
        let user_ignore = user_dir.path().join(".towerignore");
        fs::write(&user_ignore, "*.log\n[z-a]\n").unwrap();

        assert_eq!(
            walked_files(root.path(), Some(&user_ignore)),
            vec!["debug.log".to_owned()]
        );
    }

    #[test]
    fn user_ignore_accepts_absent_file_and_rejects_malformed_rules() {
        let root = TempDir::new().unwrap();
        fs::write(root.path().join("src.rs"), b"fn main() {}").unwrap();
        let missing = root.path().join("absent-user-ignore");
        assert!(
            WorkspacePathExclusion::new_with_user(root.path().to_path_buf(), Some(&missing))
                .is_ok()
        );

        let user_dir = TempDir::new().unwrap();
        let malformed = user_dir.path().join(".towerignore");
        fs::write(&malformed, "[z-a]\n").unwrap();
        assert!(matches!(
            WorkspacePathExclusion::new_with_user(root.path().to_path_buf(), Some(&malformed)),
            Err(PathExclusionError::PolicyEvaluation)
        ));
    }
}
