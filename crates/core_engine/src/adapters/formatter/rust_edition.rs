//! Resolve the Rust edition rustfmt should use for a source file.
//!
//! `cargo fmt` reads `cargo metadata` and runs rustfmt on the root file of
//! each target with that target's edition; the module files reached from a
//! root share its edition. A filter-mode rustfmt reads the source from stdin
//! and cannot find the manifest itself, so the host resolves the edition the
//! same way and substitutes it for `{rust_edition}`:
//!
//! 1. `cargo metadata --no-deps` runs on the nearest `Cargo.toml` above the
//!    file. Cargo resolves the workspace, including one selected with
//!    `package.workspace`, accepts every manifest form it supports, and
//!    reports the effective edition of each target.
//! 2. The file belongs to the target whose root file it is. Otherwise it
//!    belongs to the deepest target directory or package directory that
//!    contains it; at equal depth a target wins over its package, and a
//!    library over other targets.
//! 3. When nothing above the file owns it, as with a target root set to
//!    `path = "../shared/lib.rs"`, the packages in the child directories of
//!    its ancestors, up to the workspace root, are queried as well.
//! 4. When Cargo is unavailable or rejects the manifest, the edition is read
//!    from the manifests directly. A file that no package owns uses 2015, the
//!    default of both Cargo and rustfmt.
//!
//! Metadata is cached per queried manifest and refreshed as soon as the
//! content of any manifest it was read from changes.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::adapters::process::{ProcessRequest, TerminationStatus, run_supervised_process};
use crate::domain::NeverCancelled;

/// Edition used when no manifest declares one.
pub const DEFAULT_RUST_EDITION: &str = "2015";

/// Placeholder substituted with the edition of the file's crate.
pub const RUST_EDITION_PLACEHOLDER: &str = "{rust_edition}";

const MANIFEST: &str = "Cargo.toml";
const METADATA_TIMEOUT: Duration = Duration::from_secs(30);
const METADATA_STDOUT_LIMIT: usize = 32 * 1024 * 1024;
const METADATA_STDERR_LIMIT: usize = 64 * 1024;
const PROCESS_CLEANUP_BUDGET: Duration = Duration::from_secs(2);

/// Return the edition rustfmt should use for `file`.
///
/// `workspace_root` bounds the search for packages outside the ancestors of
/// `file` (step 3 of the module documentation).
pub fn rust_edition_for(file: &Path, workspace_root: &Path) -> String {
    let file = canonical(file);
    let Some(start) = file.parent() else {
        return DEFAULT_RUST_EDITION.to_owned();
    };
    edition_from_cargo(&file, start, workspace_root)
        .unwrap_or_else(|| edition_from_manifests(start))
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn edition_from_cargo(file: &Path, start: &Path, workspace_root: &Path) -> Option<String> {
    if let Some(manifest) = nearest_manifest(start)
        && let Some(edition) = cached_metadata(&manifest).and_then(|m| m.edition_for(file))
    {
        return Some(edition);
    }
    sibling_manifests(start, workspace_root)
        .into_iter()
        .find_map(|manifest| cached_metadata(&manifest)?.edition_for(file))
}

fn nearest_manifest(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .map(|dir| dir.join(MANIFEST))
        .find(|manifest| manifest.is_file())
}

/// Manifests of the child directories of every ancestor of `start` inside
/// `workspace_root`, nearest ancestor first. Hidden directories and `target`
/// are skipped.
fn sibling_manifests(start: &Path, workspace_root: &Path) -> Vec<PathBuf> {
    if !workspace_root.is_absolute() {
        return Vec::new();
    }
    let root = canonical(workspace_root);
    let mut manifests = Vec::new();
    for dir in start.ancestors().take_while(|dir| dir.starts_with(&root)) {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut found: Vec<PathBuf> = entries
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| !name.starts_with('.') && name != "target")
            })
            .map(|entry| entry.path().join(MANIFEST))
            .filter(|manifest| manifest.is_file())
            .collect();
        found.sort();
        manifests.extend(found);
    }
    manifests
}

// ── Cargo metadata ────────────────────────────────────────────────────────────

/// The packages of one workspace, as `cargo metadata --no-deps` reports them.
#[derive(Debug, Default)]
struct Metadata {
    /// Every manifest the metadata was read from, for cache invalidation.
    manifests: Vec<PathBuf>,
    packages: Vec<Package>,
}

#[derive(Debug)]
struct Package {
    dir: PathBuf,
    edition: String,
    targets: Vec<Target>,
}

#[derive(Debug)]
struct Target {
    root: PathBuf,
    edition: String,
    lib: bool,
}

impl Metadata {
    /// Edition of the target or package that owns `file`, if any does.
    fn edition_for(&self, file: &Path) -> Option<String> {
        let targets = self.packages.iter().flat_map(|package| {
            package.targets.iter().filter_map(move |target| {
                let exact = target.root == file;
                let dir = target.root.parent()?;
                (exact || file.starts_with(dir))
                    .then(|| ((exact, depth(dir), true, target.lib), &target.edition))
            })
        });
        let packages = self
            .packages
            .iter()
            .filter(|package| file.starts_with(&package.dir))
            .map(|package| ((false, depth(&package.dir), false, false), &package.edition));
        targets
            .chain(packages)
            .max_by_key(|(rank, _)| *rank)
            .map(|(_, edition)| edition.clone())
    }
}

fn depth(path: &Path) -> usize {
    path.components().count()
}

fn parse_metadata(json: &[u8]) -> Option<Metadata> {
    let value: Value = serde_json::from_slice(json).ok()?;
    let mut metadata = Metadata::default();
    if let Some(root) = value.get("workspace_root").and_then(Value::as_str) {
        metadata.manifests.push(Path::new(root).join(MANIFEST));
    }
    for package in value.get("packages")?.as_array()? {
        let Some(manifest) = package.get("manifest_path").and_then(Value::as_str) else {
            continue;
        };
        let manifest = PathBuf::from(manifest);
        let (Some(dir), Some(edition)) = (
            manifest.parent().map(canonical),
            package.get("edition").and_then(Value::as_str),
        ) else {
            continue;
        };
        let targets = package
            .get("targets")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(parse_target)
            .collect();
        metadata.packages.push(Package {
            dir,
            edition: edition.to_owned(),
            targets,
        });
        metadata.manifests.push(manifest);
    }
    Some(metadata)
}

fn parse_target(target: &Value) -> Option<Target> {
    let lib = target
        .get("kind")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .any(|kind| kind.ends_with("lib") || kind == "proc-macro");
    Some(Target {
        root: canonical(Path::new(target.get("src_path")?.as_str()?)),
        edition: target.get("edition")?.as_str()?.to_owned(),
        lib,
    })
}

fn run_cargo_metadata(manifest: &Path) -> Option<Metadata> {
    let outcome = run_supervised_process(
        ProcessRequest {
            argv: vec![
                "cargo".to_owned(),
                "metadata".to_owned(),
                "--no-deps".to_owned(),
                "--format-version".to_owned(),
                "1".to_owned(),
                "--offline".to_owned(),
                "--manifest-path".to_owned(),
                manifest.to_str()?.to_owned(),
            ],
            cwd: manifest.parent()?.to_path_buf(),
            deadline: Some(Instant::now() + METADATA_TIMEOUT),
            stdin: None,
            stdout_limit: Some(METADATA_STDOUT_LIMIT),
            stderr_limit: Some(METADATA_STDERR_LIMIT),
            cleanup_budget: PROCESS_CLEANUP_BUDGET,
        },
        &NeverCancelled,
    )
    .ok()?;
    let succeeded = !outcome.timed_out
        && !outcome.stdout.truncated
        && outcome.status == (TerminationStatus::Exited { code: 0 });
    succeeded
        .then(|| parse_metadata(&outcome.stdout.bytes))
        .flatten()
}

// ── Cache ─────────────────────────────────────────────────────────────────────

struct CacheEntry {
    /// Fingerprint of every manifest the entry depends on.
    inputs: Vec<(PathBuf, Option<u64>)>,
    /// `None` when Cargo failed; retried once a manifest changes.
    metadata: Option<Arc<Metadata>>,
}

impl CacheEntry {
    fn is_fresh(&self) -> bool {
        self.inputs
            .iter()
            .all(|(path, fingerprint)| manifest_fingerprint(path) == *fingerprint)
    }
}

fn cache() -> &'static Mutex<HashMap<PathBuf, CacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

fn manifest_fingerprint(path: &Path) -> Option<u64> {
    let bytes = fs::read(path).ok()?;
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    Some(hasher.finish())
}

/// Metadata for `manifest`, from the cache while no input manifest changed.
///
/// The lock is not held while Cargo runs.
fn cached_metadata(manifest: &Path) -> Option<Arc<Metadata>> {
    if let Some(entry) = cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(manifest)
        && entry.is_fresh()
    {
        return entry.metadata.clone();
    }

    // Fingerprint the queried manifest before Cargo reads it, so an edit made
    // while Cargo runs invalidates the entry.
    let mut inputs = vec![(manifest.to_path_buf(), manifest_fingerprint(manifest))];
    let metadata = run_cargo_metadata(manifest).map(Arc::new);
    if let Some(metadata) = &metadata {
        inputs.extend(
            metadata
                .manifests
                .iter()
                .map(|path| (path.clone(), manifest_fingerprint(path))),
        );
    }
    cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            manifest.to_path_buf(),
            CacheEntry {
                inputs,
                metadata: metadata.clone(),
            },
        );
    metadata
}

// ── Manifest fallback ─────────────────────────────────────────────────────────

/// Edition of the nearest package at or above `start`, read from the manifests.
///
/// Used when Cargo cannot answer. Target-specific editions are not read here.
fn edition_from_manifests(start: &Path) -> String {
    let Some((package_dir, package)) = nearest_package(start) else {
        return DEFAULT_RUST_EDITION.to_owned();
    };
    match package.get("edition") {
        Some(toml::Value::String(edition)) => edition.clone(),
        Some(toml::Value::Table(edition)) if inherits(edition) => {
            workspace_edition(package_dir, &package)
        }
        _ => DEFAULT_RUST_EDITION.to_owned(),
    }
}

fn inherits(edition: &toml::Table) -> bool {
    edition.get("workspace").and_then(toml::Value::as_bool) == Some(true)
}

fn read_manifest(dir: &Path) -> Option<toml::Table> {
    fs::read_to_string(dir.join(MANIFEST))
        .ok()?
        .parse::<toml::Table>()
        .ok()
}

/// The nearest manifest at or above `start` with a `[package]` table, or the
/// legacy `[project]` table, with the directory that holds it.
fn nearest_package(start: &Path) -> Option<(&Path, toml::Table)> {
    start.ancestors().find_map(|dir| {
        let mut manifest = read_manifest(dir)?;
        let package = manifest
            .remove("package")
            .or_else(|| manifest.remove("project"))?;
        match package {
            toml::Value::Table(package) => Some((dir, package)),
            _ => None,
        }
    })
}

/// Edition from `[workspace.package]` of the package's workspace root: the one
/// named by `package.workspace`, or else the nearest manifest at or above
/// `package_dir` with a `[workspace]` table.
fn workspace_edition(package_dir: &Path, package: &toml::Table) -> String {
    let root = match package.get("workspace").and_then(toml::Value::as_str) {
        Some(root) => read_manifest(&package_dir.join(root)),
        None => package_dir.ancestors().find_map(|dir| {
            read_manifest(dir).filter(|manifest| manifest.contains_key("workspace"))
        }),
    };
    root.as_ref()
        .and_then(|manifest| manifest.get("workspace")?.get("package")?.get("edition"))
        .and_then(toml::Value::as_str)
        .unwrap_or(DEFAULT_RUST_EDITION)
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn target(root: &str, edition: &str, lib: bool) -> Target {
        Target {
            root: PathBuf::from(root),
            edition: edition.to_owned(),
            lib,
        }
    }

    // ── Ownership ─────────────────────────────────────────────────────────────

    fn metadata() -> Metadata {
        Metadata {
            manifests: Vec::new(),
            packages: vec![
                Package {
                    dir: PathBuf::from("/ws"),
                    edition: "2018".to_owned(),
                    targets: vec![target("/ws/src/lib.rs", "2018", true)],
                },
                Package {
                    dir: PathBuf::from("/ws/app"),
                    edition: "2021".to_owned(),
                    targets: vec![
                        target("/ws/app/src/main.rs", "2021", false),
                        target("/ws/app/src/lib.rs", "2024", true),
                        target("/ws/shared/lib.rs", "2021", true),
                        target("/ws/app/tests/it.rs", "2015", false),
                    ],
                },
            ],
        }
    }

    #[test]
    fn a_target_root_takes_the_target_edition() {
        let m = metadata();
        assert_eq!(
            m.edition_for(Path::new("/ws/app/src/main.rs")).unwrap(),
            "2021"
        );
        assert_eq!(
            m.edition_for(Path::new("/ws/app/src/lib.rs")).unwrap(),
            "2024"
        );
        assert_eq!(
            m.edition_for(Path::new("/ws/app/tests/it.rs")).unwrap(),
            "2015"
        );
    }

    #[test]
    fn a_module_takes_the_edition_of_the_deepest_target_directory() {
        let m = metadata();
        assert_eq!(
            m.edition_for(Path::new("/ws/app/src/a/b.rs")).unwrap(),
            "2024"
        );
        assert_eq!(
            m.edition_for(Path::new("/ws/app/tests/common/mod.rs"))
                .unwrap(),
            "2015"
        );
        assert_eq!(m.edition_for(Path::new("/ws/src/util.rs")).unwrap(), "2018");
    }

    #[test]
    fn a_target_root_outside_its_package_owns_its_directory() {
        let m = metadata();
        assert_eq!(
            m.edition_for(Path::new("/ws/shared/lib.rs")).unwrap(),
            "2021"
        );
        assert_eq!(
            m.edition_for(Path::new("/ws/shared/util.rs")).unwrap(),
            "2021"
        );
    }

    #[test]
    fn a_file_outside_every_target_directory_takes_its_package_edition() {
        let m = metadata();
        assert_eq!(
            m.edition_for(Path::new("/ws/app/build/gen.rs")).unwrap(),
            "2021"
        );
        assert_eq!(m.edition_for(Path::new("/elsewhere/x.rs")), None);
    }

    #[test]
    fn parses_target_editions_from_cargo_metadata() {
        let json = br#"{
            "workspace_root": "/ws",
            "packages": [{
                "manifest_path": "/ws/app/Cargo.toml",
                "edition": "2021",
                "targets": [
                    {"kind": ["lib"], "src_path": "/ws/app/src/lib.rs", "edition": "2024"},
                    {"kind": ["bin"], "src_path": "/ws/app/src/main.rs", "edition": "2021"}
                ]
            }]
        }"#;
        let m = parse_metadata(json).unwrap();
        assert_eq!(
            m.manifests,
            [
                PathBuf::from("/ws/Cargo.toml"),
                PathBuf::from("/ws/app/Cargo.toml")
            ]
        );
        assert_eq!(m.packages[0].edition, "2021");
        assert!(m.packages[0].targets[0].lib);
        assert!(!m.packages[0].targets[1].lib);
        assert_eq!(
            m.edition_for(Path::new("/ws/app/src/lib.rs")).unwrap(),
            "2024"
        );
    }

    // ── Manifest fallback ─────────────────────────────────────────────────────

    #[test]
    fn fallback_uses_the_edition_of_the_nearest_package() {
        let tmp = tempdir().unwrap();
        write(
            &tmp.path().join("Cargo.toml"),
            "[package]\nname = \"outer\"\nedition = \"2018\"\n",
        );
        write(
            &tmp.path().join("inner/Cargo.toml"),
            "[package]\nname = \"inner\"\nedition = \"2024\"\n",
        );
        assert_eq!(
            edition_from_manifests(&tmp.path().join("inner/src/nested")),
            "2024"
        );
        assert_eq!(edition_from_manifests(&tmp.path().join("src")), "2018");
    }

    #[test]
    fn fallback_inherits_the_edition_from_the_workspace() {
        let tmp = tempdir().unwrap();
        write(
            &tmp.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"member\"]\n\n[workspace.package]\nedition = \"2024\"\n",
        );
        write(
            &tmp.path().join("member/Cargo.toml"),
            "[package]\nname = \"member\"\nedition.workspace = true\n",
        );
        assert_eq!(
            edition_from_manifests(&tmp.path().join("member/src")),
            "2024"
        );
    }

    #[test]
    fn fallback_follows_an_explicit_workspace_path() {
        let tmp = tempdir().unwrap();
        write(
            &tmp.path().join("root/Cargo.toml"),
            "[workspace]\nmembers = [\"../member\"]\n\n[workspace.package]\nedition = \"2024\"\n",
        );
        write(
            &tmp.path().join("member/Cargo.toml"),
            "[package]\nname = \"member\"\nworkspace = \"../root\"\nedition.workspace = true\n",
        );
        assert_eq!(
            edition_from_manifests(&tmp.path().join("member/src")),
            "2024"
        );
    }

    #[test]
    fn fallback_reads_a_legacy_project_table() {
        let tmp = tempdir().unwrap();
        write(
            &tmp.path().join("Cargo.toml"),
            "[project]\nname = \"legacy\"\nedition = \"2021\"\n",
        );
        assert_eq!(edition_from_manifests(&tmp.path().join("src")), "2021");
    }

    #[test]
    fn fallback_uses_2015_like_cargo() {
        let tmp = tempdir().unwrap();
        assert_eq!(edition_from_manifests(tmp.path()), DEFAULT_RUST_EDITION);
        write(
            &tmp.path().join("pkg/Cargo.toml"),
            "[package]\nname = \"pkg\"\n",
        );
        assert_eq!(
            edition_from_manifests(&tmp.path().join("pkg/src")),
            DEFAULT_RUST_EDITION
        );
        write(&tmp.path().join("broken/Cargo.toml"), "[package\n");
        assert_eq!(
            edition_from_manifests(&tmp.path().join("broken/src")),
            DEFAULT_RUST_EDITION
        );
    }

    // ── Through Cargo ─────────────────────────────────────────────────────────

    #[test]
    fn cargo_resolves_an_explicit_workspace_root() {
        let tmp = tempdir().unwrap();
        write(
            &tmp.path().join("root/Cargo.toml"),
            "[workspace]\nmembers = [\"../member\"]\nresolver = \"3\"\n\n[workspace.package]\nedition = \"2024\"\n",
        );
        write(
            &tmp.path().join("member/Cargo.toml"),
            "[package]\nname = \"member\"\nversion = \"0.1.0\"\nworkspace = \"../root\"\nedition.workspace = true\n",
        );
        write(&tmp.path().join("member/src/lib.rs"), "");
        assert_eq!(
            rust_edition_for(&tmp.path().join("member/src/lib.rs"), tmp.path()),
            "2024"
        );
    }

    #[test]
    fn cargo_finds_a_target_root_outside_its_package() {
        let tmp = tempdir().unwrap();
        write(
            &tmp.path().join("pkg/Cargo.toml"),
            "[package]\nname = \"pkg\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\npath = \"../shared/lib.rs\"\n",
        );
        write(&tmp.path().join("shared/lib.rs"), "mod util;\n");
        write(&tmp.path().join("shared/util.rs"), "");
        assert_eq!(
            rust_edition_for(&tmp.path().join("shared/lib.rs"), tmp.path()),
            "2024"
        );
        assert_eq!(
            rust_edition_for(&tmp.path().join("shared/util.rs"), tmp.path()),
            "2024"
        );
    }

    #[test]
    fn cargo_reports_a_target_specific_edition() {
        let tmp = tempdir().unwrap();
        write(
            &tmp.path().join("Cargo.toml"),
            "[package]\nname = \"pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nedition = \"2024\"\n",
        );
        write(&tmp.path().join("src/lib.rs"), "");
        write(&tmp.path().join("src/main.rs"), "fn main() {}\n");
        assert_eq!(
            rust_edition_for(&tmp.path().join("src/lib.rs"), tmp.path()),
            "2024"
        );
        assert_eq!(
            rust_edition_for(&tmp.path().join("src/main.rs"), tmp.path()),
            "2021"
        );
    }

    #[test]
    fn cargo_accepts_a_legacy_project_table() {
        let tmp = tempdir().unwrap();
        write(
            &tmp.path().join("Cargo.toml"),
            "[project]\nname = \"legacy\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(&tmp.path().join("src/lib.rs"), "");
        assert_eq!(
            rust_edition_for(&tmp.path().join("src/lib.rs"), tmp.path()),
            "2021"
        );
    }

    #[test]
    fn a_manifest_change_refreshes_the_cached_edition() {
        let tmp = tempdir().unwrap();
        let manifest = tmp.path().join("Cargo.toml");
        let file = tmp.path().join("src/lib.rs");
        write(
            &manifest,
            "[package]\nname = \"pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(&file, "");
        assert_eq!(rust_edition_for(&file, tmp.path()), "2021");
        write(
            &manifest,
            "[package]\nname = \"pkg\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        assert_eq!(rust_edition_for(&file, tmp.path()), "2024");
    }

    #[test]
    fn a_file_outside_any_package_uses_2015() {
        let tmp = tempdir().unwrap();
        let file = tmp.path().join("loose.rs");
        write(&file, "");
        assert_eq!(rust_edition_for(&file, tmp.path()), DEFAULT_RUST_EDITION);
    }
}
