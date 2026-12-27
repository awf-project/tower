//! Extension discovery, manifest loading, and activation — spec 25.
//!
//! # Responsibility
//!
//! This module turns a filesystem search path into a live [`ExtensionRegistry`]
//! ready to route tool calls and deliver events. It:
//!
//! 1. **Discovers** extension directories across one or more scopes
//!    (global XDG → local `<ws>/.tower/extensions/`), with `--extensions-dir` /
//!    `$TOWER_EXTENSIONS_DIR` as an override that replaces the search path.
//!
//! 2. **Reads** each `extension.toml` manifest statically — without launching the
//!    process — and skips malformed manifests with a warning (UN2 / AC5).
//!
//! 3. **Validates** that no `lazy` extension subscribes to events (UN1 / AC3):
//!    events require an already-running process; the host does not buffer history.
//!
//! 4. **Shadows** global extensions with local ones of the same name (AC1).
//!
//! 5. **Disables** extensions listed in `[extensions] disabled` (U3 / AC4).
//!
//! 6. **Activates** extensions per their `activation` field:
//!    - `eager` → [`SidecarHostAdapter::spawn`] is called immediately so the
//!      extension is running before the first file event flows (EV1 / AC2).
//!    - `lazy` → an [`ExtensionSupervisor`] is created; the child is only spawned
//!      on the first `call_tool` invocation (EV1 / AC2).
//!
//! Graceful shutdown (EV2 / AC6) is handled by [`ExtensionRegistry::drop`], which
//! sends a `shutdown` request to every registered instance. The `SidecarHostAdapter`
//! (spec 23/25) now escalates: `shutdown` request → SIGTERM → SIGKILL.
//!
//! # Hexagonal boundary
//!
//! This module lives in `adapters/extension/`. It imports `std::fs`, `std::path`,
//! and the port / adapter types. It must never be imported by `domain/`.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "startup-test-hooks")]
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use extension_protocol::{
    Activation, Capability, ExtensionFault, ExtensionManifest, InitResult, ManifestValidationError,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::host_deps::HostDeps;
use super::package::{
    ExternalPackageError, ManifestDeclarationError, load_external_package,
    validate_manifest_declaration,
};
use super::supervisor::ExtensionSupervisor;
use crate::adapters::mcp::tool_catalog::public_extension_tool_name;
use crate::domain::extension_host::{
    CancellationSignal, ExtensionApplicationError, ExtensionBuildId, ExtensionCallError,
    ExtensionId, ExtensionInstance, ExtensionRegistry,
};
use crate::ports::AgentMemoryNamespace;

// ── Default directory constants ───────────────────────────────────────────────

/// Default extensions sub-directory relative to the workspace root.
pub const DEFAULT_EXTENSIONS_SUBDIR: &str = ".tower/extensions";

/// XDG data sub-path for the global extensions scope (appended to
/// `$XDG_DATA_HOME` or `~/.local/share`).
pub const XDG_EXTENSIONS_SUBDIR: &str = "tower/extensions";

pub type ExtensionInitConfigMap = BTreeMap<String, Value>;

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExtensionSourcePrecedence {
    Explicit,
    Local,
    Global,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub(crate) struct ExtensionSource {
    pub(crate) extension_id: ExtensionId,
    pub(crate) extension_dir: PathBuf,
    pub(crate) manifest_path: PathBuf,
    pub(crate) precedence: ExtensionSourcePrecedence,
}

/// Reload-time filesystem boundaries. Keeping these operations explicit lets the
/// reload implementation report bounded errors while production retains direct
/// filesystem defaults.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReloadSourceOperation {
    ReadManifest,
    ReadExecutable,
    CreateStaging,
    CreateTemporary,
    WriteSnapshot,
    SyncSnapshot,
    SyncDirectory,
    Publish,
}

#[allow(dead_code)]
trait ReloadSourceBoundary: Send + Sync {
    fn before(&self, operation: ReloadSourceOperation, path: &Path) -> io::Result<()>;

    fn milestone(&self, milestone: ReloadMilestone) -> io::Result<()> {
        record_reload_milestone(milestone)
    }
}

#[allow(dead_code)]
struct RealReloadSourceBoundary;

impl ReloadSourceBoundary for RealReloadSourceBoundary {
    fn before(&self, _: ReloadSourceOperation, _: &Path) -> io::Result<()> {
        Ok(())
    }
}

#[allow(dead_code)]
pub(crate) struct ExtensionSourceCatalog {
    sources: Vec<ExtensionSource>,
    boundary: Arc<dyn ReloadSourceBoundary>,
}

impl Default for ExtensionSourceCatalog {
    fn default() -> Self {
        Self {
            sources: Vec::new(),
            boundary: Arc::new(RealReloadSourceBoundary),
        }
    }
}

#[allow(dead_code)]
impl ExtensionSourceCatalog {
    fn new(sources: Vec<ExtensionSource>) -> Self {
        Self {
            sources,
            boundary: Arc::new(RealReloadSourceBoundary),
        }
    }

    #[cfg(test)]
    fn with_test_boundary(
        sources: Vec<ExtensionSource>,
        boundary: Arc<dyn ReloadSourceBoundary>,
    ) -> Self {
        Self { sources, boundary }
    }

    pub(crate) fn winner(&self, extension_id: &ExtensionId) -> Option<&ExtensionSource> {
        self.sources
            .iter()
            .filter(|source| &source.extension_id == extension_id)
            .min_by_key(|source| match source.precedence {
                ExtensionSourcePrecedence::Explicit => 0,
                ExtensionSourcePrecedence::Local => 1,
                ExtensionSourcePrecedence::Global => 2,
            })
    }

    pub(crate) fn discovered_build_id(
        &self,
        extension_id: &ExtensionId,
    ) -> Result<ExtensionBuildId, ReloadSourceError> {
        let source = self
            .winner(extension_id)
            .ok_or(ReloadSourceError::UnknownExtension)?;
        let manifest = self.read_resolved_manifest(source, false, false)?;
        let executable = Path::new(&manifest.command[0]);
        self.boundary
            .before(ReloadSourceOperation::ReadExecutable, executable)
            .map_err(|_| ReloadSourceError::ExecutableUnreadable {
                path_class: "executable",
            })?;
        let mut executable =
            File::open(executable).map_err(|_| ReloadSourceError::ExecutableUnreadable {
                path_class: "executable",
            })?;
        hash_executable(&mut executable, None, &manifest.command[1..])
    }

    pub(crate) fn reload_source(
        &self,
        extension_id: &ExtensionId,
        staging_dir: &Path,
    ) -> Result<(ExtensionManifest, PinnedExecutable), ReloadSourceError> {
        let source = self
            .winner(extension_id)
            .ok_or(ReloadSourceError::UnknownExtension)?;
        // The active generation was admitted as reloadable. Re-read the retained
        // candidate without pre-filtering its policy so contract comparison can
        // report a precise ReloadPolicy mismatch instead of misclassifying the
        // active extension as disabled.
        let mut manifest = self.read_resolved_manifest(source, false, true)?;
        self.boundary.milestone(ReloadMilestone::Pin).map_err(|_| {
            ReloadSourceError::SnapshotIo {
                operation: "record_milestone",
            }
        })?;
        let pinned = self.pin_executable(
            Path::new(&manifest.command[0]),
            &manifest.command[1..],
            staging_dir,
        )?;
        manifest.command[0] = pinned.path().to_string_lossy().into_owned();
        Ok((manifest, pinned))
    }

    fn read_resolved_manifest(
        &self,
        source: &ExtensionSource,
        require_reloadable: bool,
        record_source_read: bool,
    ) -> Result<ExtensionManifest, ReloadSourceError> {
        if record_source_read {
            self.boundary
                .milestone(ReloadMilestone::SourceRead)
                .map_err(|_| ReloadSourceError::SnapshotIo {
                    operation: "record_milestone",
                })?;
        }
        self.boundary
            .before(ReloadSourceOperation::ReadManifest, &source.manifest_path)
            .map_err(|_| ReloadSourceError::SourceUnreadable {
                path_class: "manifest",
            })?;
        let contents = std::fs::read_to_string(&source.manifest_path).map_err(|_| {
            ReloadSourceError::SourceUnreadable {
                path_class: "manifest",
            }
        })?;
        let manifest: ExtensionManifest = toml::from_str(&contents)
            .map_err(|_| ReloadSourceError::ManifestInvalid { field: "manifest" })?;
        manifest
            .validate()
            .map_err(|_| ReloadSourceError::ManifestInvalid { field: "tools" })?;
        if manifest.name != source.extension_id.as_str() {
            return Err(ReloadSourceError::IdentityChanged);
        }
        if require_reloadable && manifest.reload != extension_protocol::ReloadPolicy::Stateless {
            return Err(ReloadSourceError::Disabled);
        }
        let Some(command) = manifest.command.first() else {
            return Err(ReloadSourceError::CommandResolutionFailed { field: "command" });
        };
        if command.trim().is_empty() || command.contains('\0') {
            return Err(ReloadSourceError::CommandResolutionFailed { field: "command" });
        }
        Ok(resolve_command_paths(manifest, &source.extension_dir))
    }

    fn pin_executable(
        &self,
        executable_path: &Path,
        arguments: &[String],
        staging_dir: &Path,
    ) -> Result<PinnedExecutable, ReloadSourceError> {
        self.boundary
            .before(ReloadSourceOperation::ReadExecutable, executable_path)
            .map_err(|_| ReloadSourceError::ExecutableUnreadable {
                path_class: "executable",
            })?;
        let mut executable =
            File::open(executable_path).map_err(|_| ReloadSourceError::ExecutableUnreadable {
                path_class: "executable",
            })?;
        let permissions = executable
            .metadata()
            .map_err(|_| ReloadSourceError::ExecutableUnreadable {
                path_class: "executable",
            })?
            .permissions();

        self.boundary
            .before(ReloadSourceOperation::CreateStaging, staging_dir)
            .map_err(|_| ReloadSourceError::SnapshotIo {
                operation: "create_staging",
            })?;
        std::fs::create_dir_all(staging_dir).map_err(|_| ReloadSourceError::SnapshotIo {
            operation: "create_staging",
        })?;
        let owner_dir = create_unique_pin_directory(staging_dir).map_err(|_| {
            ReloadSourceError::SnapshotIo {
                operation: "create_staging",
            }
        })?;
        let nonce = PIN_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temporary_path = owner_dir.join(format!(".snapshot-{nonce}.tmp"));
        let mut cleanup = SnapshotCleanup::new(owner_dir.clone(), temporary_path.clone());

        self.boundary
            .before(ReloadSourceOperation::CreateTemporary, &temporary_path)
            .map_err(|_| ReloadSourceError::SnapshotIo {
                operation: "create_temporary",
            })?;
        let mut temporary = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)
            .map_err(|_| ReloadSourceError::SnapshotIo {
                operation: "create_temporary",
            })?;
        self.boundary
            .before(ReloadSourceOperation::WriteSnapshot, &temporary_path)
            .map_err(|_| ReloadSourceError::SnapshotIo {
                operation: "write_snapshot",
            })?;
        let build_id = hash_executable(&mut executable, Some(&mut temporary), arguments)?;
        temporary
            .set_permissions(permissions)
            .map_err(|_| ReloadSourceError::SnapshotIo {
                operation: "set_permissions",
            })?;
        self.boundary
            .before(ReloadSourceOperation::SyncSnapshot, &temporary_path)
            .map_err(|_| ReloadSourceError::SnapshotIo {
                operation: "sync_snapshot",
            })?;
        temporary
            .sync_all()
            .map_err(|_| ReloadSourceError::SnapshotIo {
                operation: "sync_snapshot",
            })?;
        drop(temporary);

        sync_pin_directory(self.boundary.as_ref(), &owner_dir)?;
        let final_path = owner_dir.join(build_id.as_str());
        cleanup.final_path = Some(final_path.clone());
        self.boundary
            .before(ReloadSourceOperation::Publish, &final_path)
            .map_err(|_| ReloadSourceError::SnapshotPublish {
                operation: "publish",
            })?;
        std::fs::rename(&temporary_path, &final_path).map_err(|_| {
            ReloadSourceError::SnapshotPublish {
                operation: "publish",
            }
        })?;
        sync_pin_directory(self.boundary.as_ref(), &owner_dir)?;
        cleanup.disarm();

        Ok(PinnedExecutable {
            path: final_path,
            build_id,
            owner_dir,
        })
    }
}

const BUILD_ID_DOMAIN: &[u8] = b"tower.extension-build.v1\0";
static PIN_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn hash_executable(
    executable: &mut File,
    snapshot: Option<&mut File>,
    arguments: &[String],
) -> Result<ExtensionBuildId, ReloadSourceError> {
    let executable_len = executable
        .metadata()
        .map_err(|_| ReloadSourceError::ExecutableUnreadable {
            path_class: "executable",
        })?
        .len();
    hash_executable_stream(
        executable,
        snapshot.map(|file| file as &mut dyn Write),
        arguments,
        executable_len,
    )
}

pub(crate) fn resolved_manifest_build_id(
    manifest: &ExtensionManifest,
) -> Result<ExtensionBuildId, ReloadSourceError> {
    let executable = manifest
        .command
        .first()
        .ok_or(ReloadSourceError::CommandResolutionFailed { field: "command" })?;
    let mut executable =
        File::open(executable).map_err(|_| ReloadSourceError::ExecutableUnreadable {
            path_class: "executable",
        })?;
    hash_executable(&mut executable, None, &manifest.command[1..])
}

fn hash_executable_stream(
    executable: &mut impl Read,
    mut snapshot: Option<&mut dyn Write>,
    arguments: &[String],
    executable_len: u64,
) -> Result<ExtensionBuildId, ReloadSourceError> {
    let mut hasher = Sha256::new();
    hasher.update(BUILD_ID_DOMAIN);
    hasher.update(executable_len.to_be_bytes());
    let mut buffer = [0_u8; 64 * 1024];
    let mut streamed_len = 0_u64;
    loop {
        let read =
            executable
                .read(&mut buffer)
                .map_err(|_| ReloadSourceError::ExecutableUnreadable {
                    path_class: "executable",
                })?;
        if read == 0 {
            break;
        }
        streamed_len = streamed_len.checked_add(read as u64).ok_or(
            ReloadSourceError::ExecutableUnreadable {
                path_class: "executable",
            },
        )?;
        hasher.update(&buffer[..read]);
        if let Some(output) = snapshot.as_deref_mut() {
            output
                .write_all(&buffer[..read])
                .map_err(|_| ReloadSourceError::SnapshotIo {
                    operation: "write_snapshot",
                })?;
        }
    }
    if streamed_len != executable_len {
        return Err(ReloadSourceError::ExecutableUnreadable {
            path_class: "executable",
        });
    }
    hasher.update((arguments.len() as u64).to_be_bytes());
    for argument in arguments {
        hasher.update((argument.len() as u64).to_be_bytes());
        hasher.update(argument.as_bytes());
    }
    Ok(ExtensionBuildId::from_digest(hasher.finalize().into()))
}

fn create_unique_pin_directory(staging_dir: &Path) -> io::Result<PathBuf> {
    loop {
        let nonce = PIN_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let owner_dir = staging_dir.join(format!("pin-{}-{nonce}", std::process::id()));
        match std::fs::create_dir(&owner_dir) {
            Ok(()) => return Ok(owner_dir),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}

fn sync_pin_directory(
    boundary: &dyn ReloadSourceBoundary,
    owner_dir: &Path,
) -> Result<(), ReloadSourceError> {
    boundary
        .before(ReloadSourceOperation::SyncDirectory, owner_dir)
        .map_err(|_| ReloadSourceError::SnapshotIo {
            operation: "sync_directory",
        })?;
    #[cfg(unix)]
    File::open(owner_dir)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| ReloadSourceError::SnapshotIo {
            operation: "sync_directory",
        })?;
    Ok(())
}

struct SnapshotCleanup {
    owner_dir: PathBuf,
    temporary_path: PathBuf,
    final_path: Option<PathBuf>,
    armed: bool,
}

impl SnapshotCleanup {
    fn new(owner_dir: PathBuf, temporary_path: PathBuf) -> Self {
        Self {
            owner_dir,
            temporary_path,
            final_path: None,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SnapshotCleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let _ = std::fs::remove_file(&self.temporary_path);
        if let Some(path) = &self.final_path {
            let _ = std::fs::remove_file(path);
        }
        let _ = std::fs::remove_dir(&self.owner_dir);
    }
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReloadMilestone {
    SourceRead,
    Pin,
    Spawn,
}

impl ReloadMilestone {
    #[cfg(feature = "startup-test-hooks")]
    fn json_line(self) -> &'static [u8] {
        match self {
            Self::SourceRead => b"{\"milestone\":\"source_read\"}\n",
            Self::Pin => b"{\"milestone\":\"pin\"}\n",
            Self::Spawn => b"{\"milestone\":\"spawn\"}\n",
        }
    }
}

#[cfg(feature = "startup-test-hooks")]
static RELOAD_MILESTONE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

#[allow(dead_code)]
pub(crate) fn record_reload_milestone(milestone: ReloadMilestone) -> io::Result<()> {
    #[cfg(feature = "startup-test-hooks")]
    {
        let Some(control_dir) = std::env::var_os("TOWER_TEST_HELPER_CONTROL_DIR") else {
            return Ok(());
        };
        append_reload_milestone(Path::new(&control_dir), milestone)
    }
    #[cfg(not(feature = "startup-test-hooks"))]
    {
        let _ = milestone;
        Ok(())
    }
}

#[cfg(feature = "startup-test-hooks")]
fn append_reload_milestone(control_dir: &Path, milestone: ReloadMilestone) -> io::Result<()> {
    let _guard = RELOAD_MILESTONE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .map_err(|_| io::Error::other("reload milestone recorder poisoned"))?;
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(control_dir.join("host_reload.jsonl"))?;
    log.write_all(milestone.json_line())
}

#[allow(dead_code)]
#[derive(Debug, thiserror::Error)]
pub(crate) enum ReloadSourceError {
    #[error("unknown extension")]
    UnknownExtension,
    #[error("disabled extension")]
    Disabled,
    #[error("source unreadable: {path_class}")]
    SourceUnreadable { path_class: &'static str },
    #[error("manifest invalid: {field}")]
    ManifestInvalid { field: &'static str },
    #[error("extension identity changed")]
    IdentityChanged,
    #[error("command resolution failed: {field}")]
    CommandResolutionFailed { field: &'static str },
    #[error("executable unreadable: {path_class}")]
    ExecutableUnreadable { path_class: &'static str },
    #[error("snapshot I/O failed: {operation}")]
    SnapshotIo { operation: &'static str },
    #[error("snapshot publish failed: {operation}")]
    SnapshotPublish { operation: &'static str },
}

#[allow(dead_code)]
pub(crate) struct PinnedExecutable {
    path: PathBuf,
    build_id: ExtensionBuildId,
    owner_dir: PathBuf,
}

#[allow(dead_code)]
impl PinnedExecutable {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn build_id(&self) -> &ExtensionBuildId {
        &self.build_id
    }
}

impl Drop for PinnedExecutable {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_dir(&self.owner_dir);
    }
}

/// Retains a discovered eager extension's public contract when its initialize
/// handshake fails. The readiness gate then returns the typed host-boundary
/// failure instead of degrading the declared capability into "tool not found".
struct FailedEagerExtension {
    manifest: ExtensionManifest,
    fault: ExtensionFault,
}

impl ExtensionInstance for FailedEagerExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn call_tool(
        &mut self,
        _: &str,
        _: Value,
        _: &dyn CancellationSignal,
    ) -> Result<Value, ExtensionCallError> {
        Err(self.fault.clone().into())
    }

    fn deliver_event(&mut self, _: extension_protocol::Event) -> Result<(), ExtensionFault> {
        Err(self.fault.clone())
    }

    fn shutdown(&mut self) {}
}

#[derive(Clone, Copy)]
pub(crate) struct ExtensionRequestTimeouts {
    default: Option<Duration>,
    lint: Option<Duration>,
}

impl ExtensionRequestTimeouts {
    pub(crate) fn with_lint<D, L>(default: D, lint: L) -> Self
    where
        D: Into<Option<Duration>>,
        L: Into<Option<Duration>>,
    {
        Self {
            default: default.into(),
            lint: lint.into(),
        }
    }

    fn default_only<T: Into<Option<Duration>>>(default: T) -> Self {
        Self {
            default: default.into(),
            lint: None,
        }
    }

    pub(crate) fn for_extension(self, name: &str) -> Option<Duration> {
        if name == "lint" {
            self.lint.or(self.default)
        } else {
            self.default
        }
    }
}

/// Apply the host's debug capability gate to static and runtime declarations.
/// Installed extensions follow the same opt-in contract as the bundled sidecar.
pub(super) fn filter_debug_tools(manifest: &mut ExtensionManifest, rr_enabled: bool) {
    const RR_TOOLS: &[&str] = &[
        "record",
        "replay",
        "reverse_continue",
        "step_back",
        "watchpoint",
        "traces",
        "delete_trace",
        "find_origin",
        "record_and_find_origin",
    ];
    if manifest.name == "debug" && !rr_enabled {
        manifest
            .tools
            .retain(|tool| !RR_TOOLS.contains(&tool.name.as_str()));
    }
}

// ── Error / warning types ─────────────────────────────────────────────────────

/// Why a single extension manifest could not be loaded.
///
/// Load errors are non-fatal: the engine logs a warning and continues (UN2 / AC5).
#[derive(Debug)]
pub enum ManifestLoadError {
    /// `extension.toml` could not be read (I/O error).
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// `extension.toml` is not valid TOML or violates the manifest schema.
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
    InvalidDeclaration {
        path: PathBuf,
        source: ManifestValidationError,
    },
    /// The manifest is valid but violates the activation rule:
    /// a `lazy` extension cannot subscribe to events (AC3 / UN1).
    LazyWithEvents {
        /// Extension name from the manifest.
        name: String,
        /// The event subscriptions that triggered the error.
        events: Vec<String>,
    },
}

impl std::fmt::Display for ManifestLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "cannot read {}: {source}", path.display())
            }
            Self::Parse { path, source } => {
                write!(f, "invalid manifest {}: {source}", path.display())
            }
            Self::InvalidDeclaration { path, source } => {
                write!(f, "invalid declaration {}: {source}", path.display())
            }
            Self::LazyWithEvents { name, events } => write!(
                f,
                "extension '{name}' declares activation=lazy but subscribes to events {:?}; \
                 events require eager activation (the host does not buffer/replay history)",
                events
            ),
        }
    }
}

impl std::error::Error for ManifestLoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidDeclaration { source, .. } => Some(source),
            _ => None,
        }
    }
}

// ── Directory resolution ──────────────────────────────────────────────────────

/// Return the XDG global extensions directory, or `None` when no base directory
/// can be determined (e.g. a headless environment with no `HOME`).
///
/// Linux: `$XDG_DATA_HOME/tower/extensions`, else
/// `~/.local/share/tower/extensions`.
#[must_use]
pub fn global_extensions_dir() -> Option<std::path::PathBuf> {
    directories::ProjectDirs::from("", "", "tower").map(|dirs| dirs.data_dir().join("extensions"))
}

/// Resolve the ordered list of extension directories to scan — **global first,
/// local last** — so a project-local extension shadows a global one of the same
/// name.
///
/// Precedence (highest to lowest):
/// 1. `cli_arg` (`--extensions-dir`) non-empty → `[cli_arg]`. Explicit override
///    **replaces** the entire search path (single directory). Stop.
/// 2. `env_var` (`$TOWER_EXTENSIONS_DIR`) non-empty → `[env_var]`. Same replace
///    semantics. Stop.
/// 3. Multi-scope default `[global?, local]`:
///    - `global_dir` (`Some`) — XDG data dir appended with [`XDG_EXTENSIONS_SUBDIR`],
///      scanned **first** (lower precedence).
///    - local — `<workspace_root>/.tower/extensions/`, scanned **last** (wins on
///      a name collision).
///
/// Empty `cli_arg` / `env_var` strings are treated as absent (a blank environment
/// variable does not silently redirect discovery).
///
/// This function is **pure** (no filesystem or environment access) so the
/// resolution rules are unit-testable in isolation.
///
/// # Examples
///
/// ```rust
/// use std::path::{Path, PathBuf};
/// use core_engine::adapters::extension::discovery::resolve_extension_dirs;
///
/// // Explicit override takes priority.
/// let dirs = resolve_extension_dirs(Some("/custom"), None, None, Path::new("/ws"));
/// assert_eq!(dirs, vec![PathBuf::from("/custom")]);
///
/// // Default: global (XDG) then local.
/// let dirs = resolve_extension_dirs(
///     None,
///     None,
///     Some(PathBuf::from("/xdg/tower/extensions")),
///     Path::new("/ws"),
/// );
/// assert_eq!(dirs[0], PathBuf::from("/xdg/tower/extensions"));
/// assert_eq!(dirs[1], Path::new("/ws/.tower/extensions"));
/// ```
#[must_use]
pub fn resolve_extension_dirs(
    cli_arg: Option<&str>,
    env_var: Option<&str>,
    global_dir: Option<PathBuf>,
    workspace_root: &Path,
) -> Vec<PathBuf> {
    if let Some(path) = cli_arg.filter(|s| !s.is_empty()) {
        return vec![PathBuf::from(path)];
    }
    if let Some(path) = env_var.filter(|s| !s.is_empty()) {
        return vec![PathBuf::from(path)];
    }
    let local = workspace_root.join(DEFAULT_EXTENSIONS_SUBDIR);
    match global_dir {
        Some(global) => vec![global, local],
        None => vec![local],
    }
}

// ── Manifest reading ──────────────────────────────────────────────────────────

/// Read all `<dir>/extensions/<name>/extension.toml` manifests from a single
/// directory scope.
///
/// Each direct sub-directory of `dir` that contains an `extension.toml` is
/// treated as one extension. The executable is **not launched**; only the
/// manifest is parsed (U1).
///
/// Malformed manifests are collected into `errors` and skipped (UN2 / AC5); the
/// caller logs the errors as warnings and continues.
///
/// Extensions with `activation = lazy` that also declare event subscriptions
/// are rejected into `errors` (UN1 / AC3).
///
/// # Missing directory
///
/// If `dir` does not exist or cannot be read, the function returns an empty
/// `Vec` without adding any errors (graceful degradation — a missing scope is
/// not an error, matching the plugin loader pattern).
pub fn read_manifests_from_dir(
    dir: &Path,
    errors: &mut Vec<(PathBuf, ManifestLoadError)>,
) -> Vec<(PathBuf, ExtensionManifest)> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            eprintln!(
                "tower: warning — cannot read extensions dir {}: {e}",
                dir.display()
            );
            return Vec::new();
        }
    };

    let mut results = Vec::new();

    let mut subdirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    subdirs.sort();

    for ext_dir in subdirs {
        let manifest_path = ext_dir.join("extension.toml");

        let contents = match std::fs::read_to_string(&manifest_path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Sub-directory without extension.toml — not an extension, skip quietly.
                continue;
            }
            Err(source) => {
                errors.push((
                    ext_dir.clone(),
                    ManifestLoadError::Io {
                        path: manifest_path,
                        source,
                    },
                ));
                continue;
            }
        };

        let manifest: ExtensionManifest = match toml::from_str(&contents) {
            Ok(m) => m,
            Err(source) => {
                errors.push((
                    ext_dir.clone(),
                    ManifestLoadError::Parse {
                        path: manifest_path,
                        source,
                    },
                ));
                continue;
            }
        };

        match validate_manifest_declaration(&manifest) {
            Ok(()) => {}
            Err(ManifestDeclarationError::InvalidManifest(source)) => {
                errors.push((
                    ext_dir.clone(),
                    ManifestLoadError::InvalidDeclaration {
                        path: manifest_path,
                        source,
                    },
                ));
                continue;
            }
            Err(ManifestDeclarationError::LazyWithEvents) => {
                errors.push((
                    ext_dir.clone(),
                    ManifestLoadError::LazyWithEvents {
                        name: manifest.name.clone(),
                        events: manifest.events.subscribe.clone(),
                    },
                ));
                continue;
            }
        }

        results.push((ext_dir, manifest));
    }

    results
}

// ── Shadowing ─────────────────────────────────────────────────────────────────

/// Per-extension shadowing decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shadow {
    /// Register this extension.
    Keep,
    /// Shadowed by a higher-precedence (later-scope) extension of the same name.
    Overridden,
    /// A same-name extension was already kept from the **same** scope.
    DuplicateInScope,
}

/// Decide which discovered extensions to register when scanning multiple scopes.
///
/// `entries` are `(scope_index, name)` in scan order (global scopes first, local
/// last). The **winner** for a name is the entry with the highest `scope_index`;
/// on a tie (same scope) the **first** occurrence wins. Returns a `Vec<Shadow>`
/// parallel to `entries`.
///
/// # Examples
///
/// ```rust
/// use core_engine::adapters::extension::discovery::{Shadow, decide_shadowing};
///
/// // Local (scope 1) shadows global (scope 0) with the same name.
/// let entries = vec![(0usize, "ast".to_owned()), (1, "ast".to_owned())];
/// let decisions = decide_shadowing(&entries);
/// assert_eq!(decisions, vec![Shadow::Overridden, Shadow::Keep]);
/// ```
#[must_use]
pub fn decide_shadowing(entries: &[(usize, String)]) -> Vec<Shadow> {
    use std::collections::HashMap;

    // name → input index of the current winner.
    let mut winner: HashMap<&str, usize> = HashMap::new();
    for (i, (scope_idx, name)) in entries.iter().enumerate() {
        match winner.get(name.as_str()) {
            None => {
                winner.insert(name, i);
            }
            Some(&w) if *scope_idx > entries[w].0 => {
                winner.insert(name, i);
            }
            Some(_) => {}
        }
    }

    entries
        .iter()
        .enumerate()
        .map(|(i, (scope_idx, name))| {
            let w = winner[name.as_str()];
            if i == w {
                Shadow::Keep
            } else if *scope_idx == entries[w].0 {
                Shadow::DuplicateInScope
            } else {
                Shadow::Overridden
            }
        })
        .collect()
}

// ── Full pipeline ─────────────────────────────────────────────────────────────

/// Discover all extensions across `dirs`, validate manifests, apply the disable
/// list, resolve shadowing, and register survivors into a fresh
/// [`ExtensionRegistry`].
///
/// # Activation policy (EV1 / AC2)
///
/// - `activation = eager` → the extension is spawned immediately via
///   [`super::sidecar::SidecarHostAdapter::spawn`].
/// - `activation = lazy` → an [`ExtensionSupervisor`] is created; the child
///   process is spawned on the first tool invocation (supervisor handles this
///   transparently).
///
/// # Graceful degradation
///
/// - Missing scope dir → skipped silently.
/// - Malformed `extension.toml` → skipped with a stderr warning (AC5).
/// - `lazy + events` manifest → skipped with a stderr warning (AC3).
/// - Disabled extension → skipped with a stderr info line (AC4).
/// - Failed `eager` spawn → skipped with a stderr warning; startup continues.
/// - Duplicate / shadowed name → logged and skipped (AC1).
///
/// The returned registry may be empty if no valid extensions are found.
pub fn load_extensions_into_registry<T: Into<Option<Duration>>>(
    dirs: &[PathBuf],
    deps: HostDeps,
    request_timeout: T,
    disabled: &[String],
    init_configs: &ExtensionInitConfigMap,
) -> ExtensionRegistry {
    let mut registry = ExtensionRegistry::new();
    load_extensions_into_existing_registry(
        &mut registry,
        dirs,
        deps,
        request_timeout,
        disabled,
        init_configs,
    );
    registry
}

/// Discover and register extensions into an existing registry.
///
/// This is used by daemon startup so the shared registry can be injected into
/// `EngineState` before eager extensions are spawned and initialize-time
/// HostCalls can mutate files.
pub fn load_extensions_into_existing_registry<T: Into<Option<Duration>>>(
    registry: &mut ExtensionRegistry,
    dirs: &[PathBuf],
    deps: HostDeps,
    request_timeout: T,
    disabled: &[String],
    init_configs: &ExtensionInitConfigMap,
) {
    load_extensions_with_register(
        dirs,
        deps,
        request_timeout,
        disabled,
        init_configs,
        |instance, name, ext_dir| {
            if let Err(e) = registry.register(instance) {
                eprintln!(
                    "tower: warning — skipping extension '{name}' from {}: {e}",
                    ext_dir.display()
                );
            }
        },
    );
}

/// Discover and register extensions into a shared registry.
///
/// Unlike [`load_extensions_into_existing_registry`], this function never holds
/// the registry write lock while spawning eager extensions. That lets
/// initialize-time HostCalls broadcast through the same shared registry.
pub fn load_extensions_into_shared_registry<T: Into<Option<Duration>>>(
    registry: &std::sync::Arc<std::sync::RwLock<ExtensionRegistry>>,
    dirs: &[PathBuf],
    deps: HostDeps,
    request_timeout: T,
    disabled: &[String],
    init_configs: &ExtensionInitConfigMap,
) {
    load_extensions_with_register(
        dirs,
        deps,
        request_timeout,
        disabled,
        init_configs,
        |instance, name, ext_dir| {
            let mut guard = registry
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            if let Err(e) = guard.register(instance) {
                eprintln!(
                    "tower: warning — skipping extension '{name}' from {}: {e}",
                    ext_dir.display()
                );
            }
        },
    );
}

pub(crate) fn load_extensions_with_register<T: Into<Option<Duration>>>(
    dirs: &[PathBuf],
    deps: HostDeps,
    request_timeout: T,
    disabled: &[String],
    init_configs: &ExtensionInitConfigMap,
    register_instance: impl FnMut(Box<dyn ExtensionInstance>, &str, &Path),
) -> ExtensionSourceCatalog {
    load_extensions_with_register_cancellable(
        dirs,
        &[],
        deps,
        request_timeout,
        disabled,
        init_configs,
        None,
        register_instance,
    )
}

#[allow(clippy::too_many_arguments)] // Required public composition signature includes linked roots.
pub(crate) fn load_extensions_with_register_cancellable<T: Into<Option<Duration>>>(
    dirs: &[PathBuf],
    linked_roots: &[PathBuf],
    deps: HostDeps,
    request_timeout: T,
    disabled: &[String],
    init_configs: &ExtensionInitConfigMap,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
    register_instance: impl FnMut(Box<dyn ExtensionInstance>, &str, &Path),
) -> ExtensionSourceCatalog {
    load_extensions_with_register_cancellable_inner(
        dirs,
        linked_roots,
        deps,
        ExtensionRequestTimeouts::default_only(request_timeout),
        disabled,
        init_configs,
        cancelled,
        register_instance,
    )
}

#[allow(dead_code, clippy::too_many_arguments)] // Required public composition signature includes linked roots.
pub(crate) fn load_extensions_with_register_cancellable_with_timeouts(
    dirs: &[PathBuf],
    linked_roots: &[PathBuf],
    deps: HostDeps,
    request_timeouts: ExtensionRequestTimeouts,
    disabled: &[String],
    init_configs: &ExtensionInitConfigMap,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
    register_instance: impl FnMut(Box<dyn ExtensionInstance>, &str, &Path),
) -> ExtensionSourceCatalog {
    load_extensions_with_register_cancellable_inner(
        dirs,
        linked_roots,
        deps,
        request_timeouts,
        disabled,
        init_configs,
        cancelled,
        register_instance,
    )
}

#[allow(clippy::too_many_arguments)]
fn load_extensions_with_register_cancellable_inner(
    dirs: &[PathBuf],
    linked_roots: &[PathBuf],
    deps: HostDeps,
    request_timeouts: ExtensionRequestTimeouts,
    disabled: &[String],
    init_configs: &ExtensionInitConfigMap,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
    register_instance: impl FnMut(Box<dyn ExtensionInstance>, &str, &Path),
) -> ExtensionSourceCatalog {
    let Some(installed) = scan_installed_extensions(dirs, cancelled) else {
        return ExtensionSourceCatalog::default();
    };
    let mut admission = admit_installed_extensions(installed, dirs.len(), disabled, init_configs);
    if !admit_linked_extensions(
        linked_roots,
        disabled,
        init_configs,
        cancelled,
        &mut admission,
    ) {
        return ExtensionSourceCatalog::new(admission.sources);
    }
    activate_extensions(
        admission.admitted,
        &deps,
        &request_timeouts,
        init_configs,
        cancelled,
        register_instance,
    );
    ExtensionSourceCatalog::new(admission.sources)
}

fn scan_installed_extensions(
    dirs: &[PathBuf],
    cancelled: Option<&std::sync::atomic::AtomicBool>,
) -> Option<Vec<(usize, PathBuf, ExtensionManifest)>> {
    let mut entries = Vec::new();
    let mut load_errors = Vec::new();
    for (scope_idx, dir) in dirs.iter().enumerate() {
        if is_cancelled(cancelled) {
            return None;
        }
        entries.extend(
            read_manifests_from_dir(dir, &mut load_errors)
                .into_iter()
                .map(|(ext_dir, manifest)| (scope_idx, ext_dir, manifest)),
        );
    }
    for (_, error) in load_errors {
        eprintln!("tower: warning — skipping extension: {error}");
    }
    Some(entries)
}

struct ExtensionAdmission {
    admitted: Vec<(PathBuf, ExtensionManifest)>,
    reserved_identities: HashSet<String>,
    reserved_tools: HashSet<String>,
    sources: Vec<ExtensionSource>,
}

fn admit_installed_extensions(
    entries: Vec<(usize, PathBuf, ExtensionManifest)>,
    scope_count: usize,
    disabled: &[String],
    init_configs: &ExtensionInitConfigMap,
) -> ExtensionAdmission {
    let shadow_input = entries
        .iter()
        .map(|(scope, _, manifest)| (*scope, manifest.name.clone()))
        .collect::<Vec<_>>();
    let decisions = decide_shadowing(&shadow_input);
    let mut admitted = Vec::new();
    let mut reserved_identities = HashSet::new();
    let mut reserved_tools = HashSet::new();
    let mut sources = Vec::new();

    for ((scope, ext_dir, manifest), decision) in entries.into_iter().zip(decisions) {
        match decision {
            Shadow::Keep => {
                reserve_extension_contract(
                    &manifest,
                    &mut reserved_identities,
                    &mut reserved_tools,
                );
                if !extension_is_filtered(&manifest, disabled, init_configs) {
                    sources.push(ExtensionSource {
                        extension_id: ExtensionId::new(&manifest.name),
                        manifest_path: ext_dir.join("extension.toml"),
                        extension_dir: ext_dir.clone(),
                        precedence: if scope_count <= 1 {
                            ExtensionSourcePrecedence::Explicit
                        } else if scope + 1 == scope_count {
                            ExtensionSourcePrecedence::Local
                        } else {
                            ExtensionSourcePrecedence::Global
                        },
                    });
                    admitted.push((ext_dir, manifest));
                }
            }
            Shadow::Overridden => eprintln!(
                "tower: info — extension '{}' (scope {scope}) overridden by a \
                 higher-precedence (local) scope",
                manifest.name
            ),
            Shadow::DuplicateInScope => eprintln!(
                "tower: warning — skipping extension '{}': duplicate name in the same scope",
                manifest.name
            ),
        }
    }
    ExtensionAdmission {
        admitted,
        reserved_identities,
        reserved_tools,
        sources,
    }
}

fn admit_linked_extensions(
    linked_roots: &[PathBuf],
    disabled: &[String],
    init_configs: &ExtensionInitConfigMap,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
    admission: &mut ExtensionAdmission,
) -> bool {
    for (index, root) in linked_roots.iter().enumerate() {
        if is_cancelled(cancelled) {
            return false;
        }
        let package = match load_linked_package(root) {
            Ok(package) => package,
            Err(code) => {
                warn_linked_entry(index, code);
                continue;
            }
        };
        if is_cancelled(cancelled) {
            return false;
        }

        let mut manifest = package.manifest;
        if admission.reserved_identities.contains(&manifest.name) {
            warn_linked_entry(index, LinkedWarningCode::IdentityConflict);
            continue;
        }
        let exposed_tools = manifest
            .tools
            .iter()
            .map(|tool| public_extension_tool_name(&manifest.name, &tool.name))
            .collect::<Vec<_>>();
        if exposed_tools
            .iter()
            .any(|tool| admission.reserved_tools.contains(tool))
        {
            warn_linked_entry(index, LinkedWarningCode::ToolConflict);
            continue;
        }

        admission.reserved_identities.insert(manifest.name.clone());
        admission.reserved_tools.extend(exposed_tools);
        if !extension_is_filtered(&manifest, disabled, init_configs) {
            admission.sources.push(ExtensionSource {
                extension_id: ExtensionId::new(&manifest.name),
                extension_dir: package.canonical_root.clone(),
                manifest_path: package.canonical_root.join("extension.toml"),
                precedence: ExtensionSourcePrecedence::Explicit,
            });
            manifest.command[0] = package.executable.canonical_path.to_string_lossy().into();
            admission.admitted.push((package.canonical_root, manifest));
        }
    }
    true
}

fn activate_extensions(
    admitted: Vec<(PathBuf, ExtensionManifest)>,
    deps: &HostDeps,
    request_timeouts: &ExtensionRequestTimeouts,
    init_configs: &ExtensionInitConfigMap,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
    mut register_instance: impl FnMut(Box<dyn ExtensionInstance>, &str, &Path),
) {
    for (ext_dir, manifest) in admitted {
        if is_cancelled(cancelled) {
            return;
        }
        let name = manifest.name.clone();
        let init_config = init_configs.get(&name).cloned();
        let instance_timeout = request_timeouts.for_extension(&name);
        let manifest = resolve_command_paths(manifest, &ext_dir);
        let discovered_build_id = resolved_manifest_build_id(&manifest).ok();
        let instance_deps = match prepare_manifest_deps(deps, &manifest) {
            Ok(instance_deps) => instance_deps,
            Err(denial) => {
                eprintln!(
                    "tower: warning: extension '{name}' not loaded from {}: {}",
                    ext_dir.display(),
                    denial.detail()
                );
                register_instance(
                    Box::new(StorageDeniedExtension { manifest, denial }),
                    &name,
                    &ext_dir,
                );
                continue;
            }
        };
        let instance: Box<dyn ExtensionInstance> = match manifest.activation {
            Activation::Eager => match super::sidecar::SidecarHostAdapter::spawn(
                manifest.clone(),
                instance_deps,
                instance_timeout,
                init_config.clone(),
            ) {
                Ok(instance) => instance,
                Err(fault) => {
                    eprintln!(
                        "tower: warning — failed to spawn eager extension '{name}' from {}: {fault}",
                        ext_dir.display()
                    );
                    Box::new(FailedEagerExtension { manifest, fault })
                }
            },
            Activation::Lazy => Box::new(ExtensionSupervisor::new(
                manifest,
                instance_deps,
                instance_timeout,
                init_config,
            )),
        };

        let mut instance: Box<dyn ExtensionInstance> = Box::new(DiscoveredExtension {
            instance,
            build_id: discovered_build_id,
        });
        if is_cancelled(cancelled) {
            instance.shutdown();
            return;
        }
        register_instance(instance, &name, &ext_dir);
    }
}

struct DiscoveredExtension {
    instance: Box<dyn ExtensionInstance>,
    build_id: Option<ExtensionBuildId>,
}

impl ExtensionInstance for DiscoveredExtension {
    fn manifest(&self) -> &ExtensionManifest {
        self.instance.manifest()
    }

    fn initialized_contract_source(&self) -> Option<(ExtensionManifest, InitResult)> {
        self.instance.initialized_contract_source()
    }

    fn discovered_build_id(&self) -> Option<&ExtensionBuildId> {
        self.build_id.as_ref()
    }

    fn call_tool(
        &mut self,
        name: &str,
        params: serde_json::Value,
        cancellation: &dyn crate::domain::CancellationSignal,
    ) -> Result<serde_json::Value, crate::domain::extension_host::ExtensionCallError> {
        self.instance.call_tool(name, params, cancellation)
    }

    fn deliver_event(
        &mut self,
        event: extension_protocol::Event,
    ) -> Result<(), extension_protocol::ExtensionFault> {
        self.instance.deliver_event(event)
    }

    fn shutdown(&mut self) {
        self.instance.shutdown();
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
pub(crate) enum LinkedWarningCode {
    StalePath,
    UnsafePath,
    InvalidPackage,
    IdentityConflict,
    ToolConflict,
}

impl LinkedWarningCode {
    fn as_str(self) -> &'static str {
        match self {
            Self::StalePath => "stale-path",
            Self::UnsafePath => "unsafe-path",
            Self::InvalidPackage => "invalid-package",
            Self::IdentityConflict => "identity-conflict",
            Self::ToolConflict => "tool-conflict",
        }
    }
}

fn warn_linked_entry(index: usize, code: LinkedWarningCode) {
    eprintln!(
        "tower: warning — skipping linked extension entry {index} [{}]",
        code.as_str()
    );
}

fn is_cancelled(cancelled: Option<&std::sync::atomic::AtomicBool>) -> bool {
    cancelled.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
}

fn extension_is_filtered(
    manifest: &ExtensionManifest,
    disabled: &[String],
    init_configs: &ExtensionInitConfigMap,
) -> bool {
    if disabled.iter().any(|name| name == &manifest.name) {
        eprintln!(
            "tower: info — extension '{}' disabled by [extensions] disabled",
            manifest.name
        );
        return true;
    }
    manifest.name == "debug" && !init_configs.contains_key("debug")
}

fn reserve_extension_contract(
    manifest: &ExtensionManifest,
    identities: &mut HashSet<String>,
    tools: &mut HashSet<String>,
) {
    identities.insert(manifest.name.clone());
    tools.extend(
        manifest
            .tools
            .iter()
            .map(|tool| public_extension_tool_name(&manifest.name, &tool.name)),
    );
}

/// Existing config entries must already be canonical, both during link conflict
/// checks and at startup. A new CLI argument may still be a package alias.
pub(crate) fn load_linked_package(
    root: &Path,
) -> Result<super::package::ExternalPackage, LinkedWarningCode> {
    let canonical_root = validate_linked_root(root)?;
    match load_external_package(root) {
        Ok(package) => {
            let current_root = validate_linked_root(root)?;
            if package.canonical_root != canonical_root || package.canonical_root != current_root {
                return Err(LinkedWarningCode::UnsafePath);
            }
            Ok(package)
        }
        Err(error) => Err(classify_linked_package_error(root, error)),
    }
}

fn validate_linked_root(root: &Path) -> Result<PathBuf, LinkedWarningCode> {
    if !root.is_absolute() || has_explicit_dot_or_parent(root) {
        return Err(LinkedWarningCode::UnsafePath);
    }

    match std::fs::symlink_metadata(root) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(LinkedWarningCode::StalePath);
        }
        Err(_) => return Err(LinkedWarningCode::UnsafePath),
    }

    let canonical = match root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(LinkedWarningCode::StalePath);
        }
        Err(_) => return Err(LinkedWarningCode::UnsafePath),
    };
    if canonical.as_os_str() != root.as_os_str() {
        return Err(LinkedWarningCode::UnsafePath);
    }
    if !canonical.is_dir() {
        return Err(LinkedWarningCode::StalePath);
    }
    Ok(canonical)
}

fn has_explicit_dot_or_parent(path: &Path) -> bool {
    path.as_os_str()
        .as_encoded_bytes()
        .split(|byte| matches!(byte, b'/' | b'\\'))
        .any(|component| component == b"." || component == b"..")
}

fn classify_linked_package_error(root: &Path, error: ExternalPackageError) -> LinkedWarningCode {
    if let Err(code) = validate_linked_root(root) {
        return code;
    }

    match error {
        ExternalPackageError::ManifestRead => match root.join("extension.toml").canonicalize() {
            Ok(manifest) if !manifest.starts_with(root) => LinkedWarningCode::UnsafePath,
            _ => LinkedWarningCode::InvalidPackage,
        },
        ExternalPackageError::ExecutableAbsolute
        | ExternalPackageError::ExecutableTraversal
        | ExternalPackageError::ExecutableEscapesPackage => LinkedWarningCode::UnsafePath,
        _ => LinkedWarningCode::InvalidPackage,
    }
}

/// Resolve relative command paths against the extension directory.
///
/// If `manifest.command[0]` does not start with `/` and is not empty, it is
/// treated as a path relative to `ext_dir` (e.g. `./my-ext` → `<ext_dir>/my-ext`).
/// Absolute paths and bare executable names (no directory separator) are left
/// unchanged so that executables on `$PATH` still resolve correctly.
fn resolve_command_paths(mut manifest: ExtensionManifest, ext_dir: &Path) -> ExtensionManifest {
    if let Some(cmd) = manifest.command.first_mut() {
        let p = Path::new(cmd.as_str());
        // Any RELATIVE command — including a bare binary name like `ast_extension`
        // or a nested `bin/my-ext` — is resolved relative to the extension
        // directory, because an extension ships its sidecar binary alongside its
        // `extension.toml` (this matches the manifest's documented contract).
        // An absolute command is used verbatim. A bare name is NOT a PATH lookup:
        // the extension's executable lives in its own directory, not on $PATH.
        if p.is_relative() {
            // Strip `CurDir` (`.`) components before joining so that `./my-ext`
            // resolved against `/dir` gives `/dir/my-ext` rather than
            // `/dir/./my-ext`.
            use std::path::Component;
            let normalized: PathBuf = p
                .components()
                .filter(|c| !matches!(c, Component::CurDir))
                .collect();
            let resolved = ext_dir.join(normalized);
            *cmd = resolved.to_string_lossy().into_owned();
        }
    }
    manifest
}

/// Why the host withholds agent memory storage from a manifest that needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StorageDenial {
    /// The `agent_memory` manifest does not declare `agent_memory_storage`.
    NotDeclared,
    /// Another extension declares `agent_memory_storage`.
    NotPermitted,
    /// The canonical workspace identity the namespace derives from is unavailable.
    WorkspaceIdentityUnavailable,
}

impl StorageDenial {
    /// JSON-RPC application error code for a tool call on a denied extension.
    const ERROR_CODE: i32 = -32_008;

    fn reason(self) -> &'static str {
        match self {
            Self::NotDeclared => "not_declared",
            Self::NotPermitted => "not_permitted",
            Self::WorkspaceIdentityUnavailable => "workspace_identity_unavailable",
        }
    }

    fn detail(self) -> &'static str {
        match self {
            Self::NotDeclared => {
                "its manifest does not declare the agent_memory_storage capability"
            }
            Self::NotPermitted => {
                "only the 'agent_memory' extension may use the agent_memory_storage capability"
            }
            Self::WorkspaceIdentityUnavailable => {
                "the workspace root could not be resolved to derive its agent memory namespace"
            }
        }
    }
}

/// Stands in for an extension the host refused to spawn because it would run
/// without the agent memory storage it needs. Every tool call answers with the
/// typed reason instead of a protocol fault that would end in quarantine.
struct StorageDeniedExtension {
    manifest: ExtensionManifest,
    denial: StorageDenial,
}

impl StorageDeniedExtension {
    fn application_error(&self) -> ExtensionApplicationError {
        ExtensionApplicationError {
            code: StorageDenial::ERROR_CODE,
            message: format!(
                "extension '{}' not loaded: {}",
                self.manifest.name,
                self.denial.detail()
            ),
            data: Some(serde_json::json!({
                "extension": self.manifest.name,
                "capability": "agent_memory_storage",
                "reason": self.denial.reason(),
            })),
        }
    }
}

impl ExtensionInstance for StorageDeniedExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn call_tool(
        &mut self,
        _: &str,
        _: Value,
        _: &dyn CancellationSignal,
    ) -> Result<Value, ExtensionCallError> {
        Err(ExtensionCallError::Application(self.application_error()))
    }

    fn deliver_event(&mut self, _: extension_protocol::Event) -> Result<(), ExtensionFault> {
        Ok(())
    }

    fn shutdown(&mut self) {}
}

/// Bind storage to the manifest selected by normal scope precedence. Only the host
/// supplies the project and extension identifiers used to derive the namespace.
///
/// Returns the reason when the manifest needs storage the host will not grant, so
/// the caller reports it instead of spawning a sidecar that cannot initialize.
fn prepare_manifest_deps(
    deps: &HostDeps,
    manifest: &ExtensionManifest,
) -> Result<HostDeps, StorageDenial> {
    let memory = Capability::AgentMemoryStorage;
    let declared = super::sidecar::declares_capability(manifest, &memory);
    let permitted = super::sidecar::capability_allowed_for_manifest(manifest, &memory);
    if declared && !permitted {
        return Err(StorageDenial::NotPermitted);
    }
    let mut instance = deps.clone();
    instance.agent_memory_namespace = None;
    if deps.agent_memory_storage.is_none() || !permitted {
        instance.agent_memory_storage = None;
        return Ok(instance);
    }
    if !declared {
        return Err(StorageDenial::NotDeclared);
    }
    instance.agent_memory_namespace = deps
        .fs
        .workspace_root()
        .and_then(|root| root.canonicalize().ok())
        .and_then(|workspace| {
            AgentMemoryNamespace::from_trusted_identity(
                workspace.as_os_str().as_encoded_bytes(),
                manifest.name.as_bytes(),
            )
            .ok()
        });
    if instance.agent_memory_namespace.is_none() {
        return Err(StorageDenial::WorkspaceIdentityUnavailable);
    }
    Ok(instance)
}

pub(crate) fn prepare_reload_manifest_deps(
    deps: &HostDeps,
    manifest: &ExtensionManifest,
) -> Result<HostDeps, ()> {
    prepare_manifest_deps(deps, manifest).map_err(|_| ())
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use extension_protocol::manifest::{CapabilitiesSection, EventsSection};
    use extension_protocol::{
        Activation, ExtensionManifest, ManifestValidationError, ReloadPolicy, ToolDecl,
    };
    use tempfile::TempDir;

    use super::{
        ExtensionInitConfigMap, ExtensionSource, ExtensionSourceCatalog, ExtensionSourcePrecedence,
        ManifestLoadError, ReloadMilestone, ReloadSourceBoundary, ReloadSourceError,
        ReloadSourceOperation, Shadow, decide_shadowing, hash_executable_stream,
        read_manifests_from_dir, resolve_extension_dirs,
    };
    use crate::domain::extension_host::ExtensionId;

    // ── Helpers ───────────────────────────────────────────────────────────────

    fn write_manifest(dir: &Path, name: &str, toml: &str) {
        let ext_dir = dir.join(name);
        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::write(ext_dir.join("extension.toml"), toml).unwrap();
    }

    fn minimal_manifest_toml(name: &str, activation: &str) -> String {
        format!(
            r#"name = "{name}"
version = "0.1.0"
command = ["./{name}"]
activation = "{activation}"
"#
        )
    }

    fn manifest_with_events(name: &str, activation: &str) -> String {
        format!(
            r#"name = "{name}"
version = "0.1.0"
command = ["./{name}"]
activation = "{activation}"

[events]
subscribe = ["event/fileChanged"]
"#
        )
    }

    fn reload_manifest(
        name: &str,
        command: Vec<String>,
        reload: ReloadPolicy,
    ) -> ExtensionManifest {
        ExtensionManifest {
            name: name.to_owned(),
            version: "0.1.0".to_owned(),
            command,
            activation: Activation::Lazy,
            reload,
            tools: Vec::new(),
            events: EventsSection::default(),
            capabilities: CapabilitiesSection::default(),
        }
    }

    fn write_reload_source(
        root: &Path,
        directory: &str,
        extension_id: &str,
        executable: &[u8],
        arguments: &[&str],
        precedence: ExtensionSourcePrecedence,
    ) -> ExtensionSource {
        let extension_dir = root.join(directory);
        std::fs::create_dir_all(&extension_dir).unwrap();
        let executable_path = extension_dir.join("sidecar");
        std::fs::write(&executable_path, executable).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&executable_path, std::fs::Permissions::from_mode(0o751)).unwrap();
        let mut command = vec!["./sidecar".to_owned()];
        command.extend(arguments.iter().map(|argument| (*argument).to_owned()));
        let manifest = reload_manifest(extension_id, command, ReloadPolicy::Stateless);
        let manifest_path = extension_dir.join("extension.toml");
        std::fs::write(&manifest_path, toml::to_string(&manifest).unwrap()).unwrap();
        ExtensionSource {
            extension_id: ExtensionId::new(extension_id),
            extension_dir,
            manifest_path,
            precedence,
        }
    }

    #[derive(Default)]
    struct RecordingReloadBoundary {
        fail_on: Option<ReloadSourceOperation>,
        operations: Mutex<Vec<(ReloadSourceOperation, PathBuf)>>,
        milestones: Mutex<Vec<ReloadMilestone>>,
    }

    impl RecordingReloadBoundary {
        fn failing(operation: ReloadSourceOperation) -> Self {
            Self {
                fail_on: Some(operation),
                operations: Mutex::new(Vec::new()),
                milestones: Mutex::new(Vec::new()),
            }
        }

        fn paths_for(&self, operation: ReloadSourceOperation) -> Vec<PathBuf> {
            self.operations
                .lock()
                .unwrap()
                .iter()
                .filter(|(observed, _)| *observed == operation)
                .map(|(_, path)| path.clone())
                .collect()
        }

        fn operation_index(&self, operation: ReloadSourceOperation) -> usize {
            self.operations
                .lock()
                .unwrap()
                .iter()
                .position(|(observed, _)| *observed == operation)
                .expect("reload boundary operation must be recorded")
        }

        fn milestones(&self) -> Vec<ReloadMilestone> {
            self.milestones.lock().unwrap().clone()
        }
    }

    impl ReloadSourceBoundary for RecordingReloadBoundary {
        fn before(&self, operation: ReloadSourceOperation, path: &Path) -> std::io::Result<()> {
            self.operations
                .lock()
                .unwrap()
                .push((operation, path.to_path_buf()));
            if self.fail_on == Some(operation) {
                return Err(std::io::Error::other("PRIVATE_BOUNDARY_OS_ERROR"));
            }
            Ok(())
        }

        fn milestone(&self, milestone: ReloadMilestone) -> std::io::Result<()> {
            self.milestones.lock().unwrap().push(milestone);
            Ok(())
        }
    }

    fn source_catalog(sources: Vec<ExtensionSource>) -> ExtensionSourceCatalog {
        ExtensionSourceCatalog::with_test_boundary(
            sources,
            Arc::new(RecordingReloadBoundary::default()),
        )
    }

    fn source_catalog_with_boundary(
        sources: Vec<ExtensionSource>,
        boundary: Arc<RecordingReloadBoundary>,
    ) -> ExtensionSourceCatalog {
        ExtensionSourceCatalog::with_test_boundary(sources, boundary)
    }

    fn assert_reload_error_is_private(error: &ReloadSourceError, forbidden: &[&str]) {
        let display = error.to_string();
        let debug = format!("{error:?}");
        for value in forbidden {
            assert!(
                !display.contains(value),
                "Display leaked {value:?}: {display}"
            );
            assert!(!debug.contains(value), "Debug leaked {value:?}: {debug}");
        }
    }

    fn expect_reload_error(
        result: Result<(ExtensionManifest, super::PinnedExecutable), ReloadSourceError>,
    ) -> ReloadSourceError {
        result.err().expect("reload must return a typed error")
    }

    fn assert_staging_is_empty(staging: &Path) {
        assert_eq!(std::fs::read_dir(staging).unwrap().count(), 0);
    }

    fn failure_catalog(
        retained: ExtensionSource,
        boundary: Arc<RecordingReloadBoundary>,
    ) -> ExtensionSourceCatalog {
        let lower_precedence_sentinel = ExtensionSource {
            extension_id: retained.extension_id.clone(),
            extension_dir: retained.extension_dir.join("PRIVATE_LOWER_PRECEDENCE_DIR"),
            manifest_path: retained
                .extension_dir
                .join("PRIVATE_LOWER_PRECEDENCE_MANIFEST"),
            precedence: ExtensionSourcePrecedence::Global,
        };
        source_catalog_with_boundary(vec![lower_precedence_sentinel, retained], boundary)
    }

    fn assert_only_retained_manifest_was_read(
        boundary: &RecordingReloadBoundary,
        retained_manifest: &Path,
    ) {
        assert_eq!(
            boundary.paths_for(ReloadSourceOperation::ReadManifest),
            vec![retained_manifest.to_path_buf()],
            "a reload failure must not fall through to a lower-precedence source"
        );
    }

    #[test]
    fn reload_source_rereads_only_the_retained_winner_with_existing_precedence() {
        let workspace = TempDir::new().unwrap();
        let staging = workspace.path().join("staging");
        std::fs::create_dir(&staging).unwrap();
        let global = write_reload_source(
            workspace.path(),
            "global",
            "reloadable",
            b"global executable",
            &["--global"],
            ExtensionSourcePrecedence::Global,
        );
        let local = write_reload_source(
            workspace.path(),
            "local",
            "reloadable",
            b"local executable",
            &["--local"],
            ExtensionSourcePrecedence::Local,
        );
        let explicit = write_reload_source(
            workspace.path(),
            "explicit-first",
            "reloadable",
            b"explicit executable",
            &["--winner"],
            ExtensionSourcePrecedence::Explicit,
        );
        let duplicate = write_reload_source(
            workspace.path(),
            "explicit-second",
            "reloadable",
            b"duplicate executable",
            &["--duplicate"],
            ExtensionSourcePrecedence::Explicit,
        );
        let extension_id = ExtensionId::new("reloadable");
        let read_manifest = |source: &ExtensionSource| {
            toml::from_str::<ExtensionManifest>(
                &std::fs::read_to_string(&source.manifest_path).unwrap(),
            )
            .unwrap()
        };

        let retained_default_sources = super::admit_installed_extensions(
            vec![
                (0, global.extension_dir.clone(), read_manifest(&global)),
                (1, local.extension_dir.clone(), read_manifest(&local)),
            ],
            2,
            &[],
            &ExtensionInitConfigMap::default(),
        )
        .sources;
        let retained_default_catalog = ExtensionSourceCatalog::new(retained_default_sources);
        assert_eq!(
            retained_default_catalog
                .winner(&extension_id)
                .unwrap()
                .manifest_path,
            local.manifest_path,
            "production admission must retain the local winner over the global source"
        );

        let retained_explicit_sources = super::admit_installed_extensions(
            vec![
                (0, explicit.extension_dir.clone(), read_manifest(&explicit)),
                (
                    0,
                    duplicate.extension_dir.clone(),
                    read_manifest(&duplicate),
                ),
            ],
            1,
            &[],
            &ExtensionInitConfigMap::default(),
        )
        .sources;
        let retained_explicit_catalog = ExtensionSourceCatalog::new(retained_explicit_sources);
        assert_eq!(
            retained_explicit_catalog
                .winner(&extension_id)
                .unwrap()
                .manifest_path,
            explicit.manifest_path,
            "production admission must retain the first winner within one explicit scope"
        );

        assert_eq!(
            source_catalog(vec![global.clone()])
                .winner(&extension_id)
                .unwrap()
                .extension_dir,
            global.extension_dir
        );
        assert_eq!(
            source_catalog(vec![global.clone(), local.clone()])
                .winner(&extension_id)
                .unwrap()
                .extension_dir,
            local.extension_dir
        );
        let boundary = Arc::new(RecordingReloadBoundary::default());
        let catalog = source_catalog_with_boundary(
            vec![
                global.clone(),
                local.clone(),
                explicit.clone(),
                duplicate.clone(),
            ],
            Arc::clone(&boundary),
        );
        assert_eq!(
            catalog.winner(&extension_id).unwrap().extension_dir,
            explicit.extension_dir
        );

        for losing in [&global, &local, &duplicate] {
            std::fs::write(
                &losing.manifest_path,
                "name = \"wrong_identity\"\nversion = \"secret-manifest\"\ncommand = []\nreload = \"stateless\"\n",
            )
            .unwrap();
            std::fs::write(losing.extension_dir.join("sidecar"), b"mutated loser").unwrap();
        }

        let (manifest, pinned) = catalog.reload_source(&extension_id, &staging).unwrap();
        assert_eq!(
            std::fs::read(pinned.path()).unwrap(),
            b"explicit executable"
        );
        assert_eq!(manifest.command[0], pinned.path().to_string_lossy());
        assert_eq!(&manifest.command[1..], ["--winner"]);
        assert_eq!(
            boundary.paths_for(ReloadSourceOperation::ReadManifest),
            vec![explicit.manifest_path.clone()],
            "reload must open only the retained winning manifest, never read and discard a loser"
        );

        #[cfg(unix)]
        {
            let linked_root = workspace.path().join("linked-reloadable");
            write_linked_package(
                &linked_root,
                "linked_reloadable",
                "linked_tool",
                "lazy",
                "#!/bin/sh\nexit 0\n",
            );
            let linked_manifest_path = linked_root.join("extension.toml");
            let linked_manifest = std::fs::read_to_string(&linked_manifest_path)
                .unwrap()
                .replace("\n\n[[tools]]", "\nreload = \"stateless\"\n\n[[tools]]");
            std::fs::write(&linked_manifest_path, linked_manifest).unwrap();

            let mut activated = Vec::new();
            let linked_catalog = super::load_extensions_with_register_cancellable(
                &[],
                std::slice::from_ref(&linked_root),
                make_host_deps(),
                Duration::from_secs(2),
                &[],
                &ExtensionInitConfigMap::default(),
                None,
                |_, name, root| activated.push((name.to_owned(), root.to_path_buf())),
            );
            let canonical_root = linked_root.canonicalize().unwrap();
            assert_eq!(
                activated,
                vec![("linked_reloadable".to_owned(), canonical_root.clone())]
            );
            let linked_source = linked_catalog
                .winner(&ExtensionId::new("linked_reloadable"))
                .expect("an admitted linked extension must retain its reload source");
            assert_eq!(linked_source.extension_dir, canonical_root);
            assert_eq!(
                linked_source.manifest_path,
                canonical_root.join("extension.toml")
            );
            assert_eq!(
                linked_source.precedence,
                ExtensionSourcePrecedence::Explicit
            );
        }
    }

    #[test]
    fn executable_hash_rejects_a_stream_that_outgrows_its_snapshot_length() {
        let mut executable = std::io::Cursor::new(b"changed executable bytes".to_vec());

        let error = hash_executable_stream(&mut executable, None, &[], 4).unwrap_err();

        assert!(matches!(
            error,
            ReloadSourceError::ExecutableUnreadable {
                path_class: "executable"
            }
        ));
    }

    #[test]
    fn pinned_executable_preserves_one_immutable_build() {
        let workspace = TempDir::new().unwrap();
        let staging = workspace.path().join("staging");
        std::fs::create_dir(&staging).unwrap();
        let source = write_reload_source(
            workspace.path(),
            "selected",
            "reloadable",
            b"selected executable bytes",
            &["--profile", "alpha"],
            ExtensionSourcePrecedence::Local,
        );
        let source_executable = source.extension_dir.join("sidecar");
        let boundary = Arc::new(RecordingReloadBoundary::default());
        let catalog = source_catalog_with_boundary(vec![source.clone()], Arc::clone(&boundary));
        let extension_id = ExtensionId::new("reloadable");
        let discovered = catalog.discovered_build_id(&extension_id).unwrap();
        assert!(
            boundary.milestones().is_empty(),
            "initial generation discovery must emit neither reload milestone"
        );
        assert_staging_is_empty(&staging);
        for operation in [
            ReloadSourceOperation::CreateStaging,
            ReloadSourceOperation::CreateTemporary,
            ReloadSourceOperation::WriteSnapshot,
            ReloadSourceOperation::SyncSnapshot,
            ReloadSourceOperation::SyncDirectory,
            ReloadSourceOperation::Publish,
        ] {
            assert!(
                boundary.paths_for(operation).is_empty(),
                "initial discovery must not publish a pinned artifact ({operation:?})"
            );
        }

        let (first_manifest, first) = catalog.reload_source(&extension_id, &staging).unwrap();
        let (_, second) = catalog.reload_source(&extension_id, &staging).unwrap();
        assert_eq!(
            boundary.milestones(),
            vec![
                ReloadMilestone::SourceRead,
                ReloadMilestone::Pin,
                ReloadMilestone::SourceRead,
                ReloadMilestone::Pin,
            ]
        );
        assert_eq!(first.build_id(), &discovered);
        assert_eq!(second.build_id(), &discovered);
        assert_ne!(first.path(), second.path());
        assert_eq!(
            first.path().file_name().unwrap().to_string_lossy(),
            first.build_id().as_str()
        );
        assert_eq!(first_manifest.command[0], first.path().to_string_lossy());
        assert_eq!(&first_manifest.command[1..], ["--profile", "alpha"]);
        assert!(
            boundary.operation_index(ReloadSourceOperation::SyncSnapshot)
                < boundary.operation_index(ReloadSourceOperation::Publish)
        );
        assert!(
            boundary.operation_index(ReloadSourceOperation::SyncDirectory)
                < boundary.operation_index(ReloadSourceOperation::Publish)
        );

        std::fs::write(&source_executable, b"replacement executable bytes").unwrap();
        assert_eq!(
            std::fs::read(first.path()).unwrap(),
            b"selected executable bytes"
        );
        assert_eq!(
            std::fs::read(second.path()).unwrap(),
            b"selected executable bytes"
        );
        #[cfg(unix)]
        {
            assert_eq!(
                std::fs::metadata(first.path())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o751
            );
            assert_eq!(
                std::fs::metadata(second.path())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o751
            );
        }

        let different_arguments = write_reload_source(
            workspace.path(),
            "different-arguments",
            "other_reloadable",
            b"selected executable bytes",
            &["--profile", "beta"],
            ExtensionSourcePrecedence::Local,
        );
        let different_id = source_catalog(vec![different_arguments])
            .discovered_build_id(&ExtensionId::new("other_reloadable"))
            .unwrap();
        assert_ne!(different_id, discovered);

        let different_bytes = write_reload_source(
            workspace.path(),
            "different-bytes",
            "same_arguments_different_bytes",
            b"different executable bytes",
            &["--profile", "alpha"],
            ExtensionSourcePrecedence::Local,
        );
        let different_bytes_id = source_catalog(vec![different_bytes])
            .discovered_build_id(&ExtensionId::new("same_arguments_different_bytes"))
            .unwrap();
        assert_ne!(different_bytes_id, discovered);

        let first_path = first.path().to_path_buf();
        let first_owner = first_path.parent().unwrap().to_path_buf();
        let second_path = second.path().to_path_buf();
        let second_owner = second_path.parent().unwrap().to_path_buf();
        drop(first);
        assert!(!first_path.exists());
        assert!(!first_owner.exists());
        assert!(second_path.exists());
        assert!(second_owner.exists());
        #[cfg(unix)]
        assert_eq!(
            std::fs::metadata(&second_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o751,
            "the surviving guard remains executable after its peer releases its owned artifact"
        );
        drop(second);
        assert!(!second_path.exists());
        assert!(!second_owner.exists());
    }

    #[test]
    fn reload_source_reports_exact_typed_failures() {
        let workspace = TempDir::new().unwrap();
        let staging = workspace.path().join("staging");
        std::fs::create_dir(&staging).unwrap();
        let extension_id = ExtensionId::new("reloadable");

        let boundary = Arc::new(RecordingReloadBoundary::default());
        let error = expect_reload_error(
            source_catalog_with_boundary(Vec::new(), Arc::clone(&boundary))
                .reload_source(&extension_id, &staging),
        );
        assert!(matches!(error, ReloadSourceError::UnknownExtension));
        assert!(
            boundary
                .paths_for(ReloadSourceOperation::ReadManifest)
                .is_empty()
        );
        assert_staging_is_empty(&staging);

        let disabled = write_reload_source(
            workspace.path(),
            "disabled",
            "reloadable",
            b"disabled executable",
            &["--secret-disabled-argument"],
            ExtensionSourcePrecedence::Explicit,
        );
        let mut disabled_manifest = reload_manifest(
            "reloadable",
            vec![
                "./sidecar".to_owned(),
                "--secret-disabled-argument".to_owned(),
            ],
            ReloadPolicy::Unsupported,
        );
        disabled_manifest.version = "secret-disabled-manifest".to_owned();
        std::fs::write(
            &disabled.manifest_path,
            toml::to_string(&disabled_manifest).unwrap(),
        )
        .unwrap();
        let retained_manifest = disabled.manifest_path.clone();
        let boundary = Arc::new(RecordingReloadBoundary::default());
        let (candidate, pinned) = failure_catalog(disabled, Arc::clone(&boundary))
            .reload_source(&extension_id, &staging)
            .expect("candidate policy is compared against the active contract after pinning");
        assert_eq!(candidate.reload, ReloadPolicy::Unsupported);
        assert_only_retained_manifest_was_read(&boundary, &retained_manifest);
        drop(pinned);
        assert_staging_is_empty(&staging);

        let unreadable = ExtensionSource {
            extension_id: extension_id.clone(),
            extension_dir: workspace.path().join("unreadable-source-dir"),
            manifest_path: workspace.path().join("secret-unreadable-manifest-path"),
            precedence: ExtensionSourcePrecedence::Explicit,
        };
        let retained_manifest = unreadable.manifest_path.clone();
        let boundary = Arc::new(RecordingReloadBoundary::default());
        let error = expect_reload_error(
            failure_catalog(unreadable, Arc::clone(&boundary))
                .reload_source(&extension_id, &staging),
        );
        assert!(matches!(
            error,
            ReloadSourceError::SourceUnreadable {
                path_class: "manifest"
            }
        ));
        assert_only_retained_manifest_was_read(&boundary, &retained_manifest);
        assert_reload_error_is_private(&error, &["secret-unreadable-manifest-path"]);
        assert_staging_is_empty(&staging);

        let invalid = write_reload_source(
            workspace.path(),
            "invalid",
            "reloadable",
            b"invalid executable",
            &[],
            ExtensionSourcePrecedence::Explicit,
        );
        let mut invalid_manifest = reload_manifest(
            "reloadable",
            vec!["./sidecar".to_owned()],
            ReloadPolicy::Stateless,
        );
        invalid_manifest.version = "secret-invalid-manifest".to_owned();
        invalid_manifest.tools.push(ToolDecl {
            name: String::new(),
            description: "secret tool description".to_owned(),
            schema_json: "{}".to_owned(),
        });
        std::fs::write(
            &invalid.manifest_path,
            toml::to_string(&invalid_manifest).unwrap(),
        )
        .unwrap();
        let retained_manifest = invalid.manifest_path.clone();
        let boundary = Arc::new(RecordingReloadBoundary::default());
        let error = expect_reload_error(
            failure_catalog(invalid, Arc::clone(&boundary)).reload_source(&extension_id, &staging),
        );
        assert!(matches!(
            error,
            ReloadSourceError::ManifestInvalid { field: "tools" }
        ));
        assert_only_retained_manifest_was_read(&boundary, &retained_manifest);
        assert_reload_error_is_private(&error, &["secret-invalid-manifest", "secret tool"]);
        assert_staging_is_empty(&staging);

        let changed = write_reload_source(
            workspace.path(),
            "identity-changed",
            "reloadable",
            b"identity executable",
            &[],
            ExtensionSourcePrecedence::Explicit,
        );
        let changed_manifest = reload_manifest(
            "secret_changed_identity",
            vec!["./sidecar".to_owned()],
            ReloadPolicy::Stateless,
        );
        std::fs::write(
            &changed.manifest_path,
            toml::to_string(&changed_manifest).unwrap(),
        )
        .unwrap();
        let retained_manifest = changed.manifest_path.clone();
        let boundary = Arc::new(RecordingReloadBoundary::default());
        let error = expect_reload_error(
            failure_catalog(changed, Arc::clone(&boundary)).reload_source(&extension_id, &staging),
        );
        assert!(matches!(error, ReloadSourceError::IdentityChanged));
        assert_only_retained_manifest_was_read(&boundary, &retained_manifest);
        assert_reload_error_is_private(&error, &["secret_changed_identity"]);
        assert_staging_is_empty(&staging);

        let empty_command = write_reload_source(
            workspace.path(),
            "empty-command",
            "reloadable",
            b"unused executable",
            &[],
            ExtensionSourcePrecedence::Explicit,
        );
        let empty_manifest = reload_manifest("reloadable", Vec::new(), ReloadPolicy::Stateless);
        std::fs::write(
            &empty_command.manifest_path,
            toml::to_string(&empty_manifest).unwrap(),
        )
        .unwrap();
        let retained_manifest = empty_command.manifest_path.clone();
        let boundary = Arc::new(RecordingReloadBoundary::default());
        let error = expect_reload_error(
            failure_catalog(empty_command, Arc::clone(&boundary))
                .reload_source(&extension_id, &staging),
        );
        assert!(matches!(
            error,
            ReloadSourceError::CommandResolutionFailed { field: "command" }
        ));
        assert_only_retained_manifest_was_read(&boundary, &retained_manifest);
        assert_staging_is_empty(&staging);

        for (directory, command) in [
            ("blank-command", "  \t"),
            ("nul-command", "secret\0command"),
        ] {
            let invalid_command = write_reload_source(
                workspace.path(),
                directory,
                "reloadable",
                b"unused executable",
                &[],
                ExtensionSourcePrecedence::Explicit,
            );
            let invalid_manifest = reload_manifest(
                "reloadable",
                vec![command.to_owned()],
                ReloadPolicy::Stateless,
            );
            std::fs::write(
                &invalid_command.manifest_path,
                toml::to_string(&invalid_manifest).unwrap(),
            )
            .unwrap();
            let retained_manifest = invalid_command.manifest_path.clone();
            let boundary = Arc::new(RecordingReloadBoundary::default());
            let error = expect_reload_error(
                failure_catalog(invalid_command, Arc::clone(&boundary))
                    .reload_source(&extension_id, &staging),
            );
            assert!(matches!(
                error,
                ReloadSourceError::CommandResolutionFailed { field: "command" }
            ));
            assert_only_retained_manifest_was_read(&boundary, &retained_manifest);
            assert_reload_error_is_private(&error, &[command]);
            assert_staging_is_empty(&staging);
        }

        let missing_executable = write_reload_source(
            workspace.path(),
            "missing-executable",
            "reloadable",
            b"soon removed",
            &["--secret-missing-argument"],
            ExtensionSourcePrecedence::Explicit,
        );
        let secret_executable = missing_executable.extension_dir.join("sidecar");
        std::fs::remove_file(&secret_executable).unwrap();
        let retained_manifest = missing_executable.manifest_path.clone();
        let boundary = Arc::new(RecordingReloadBoundary::default());
        let error = expect_reload_error(
            failure_catalog(missing_executable, Arc::clone(&boundary))
                .reload_source(&extension_id, &staging),
        );
        assert!(matches!(
            error,
            ReloadSourceError::ExecutableUnreadable {
                path_class: "executable"
            }
        ));
        assert_only_retained_manifest_was_read(&boundary, &retained_manifest);
        assert_reload_error_is_private(&error, &["missing-executable", "secret-missing-argument"]);
        assert_staging_is_empty(&staging);

        let snapshot_source = write_reload_source(
            workspace.path(),
            "snapshot-io",
            "reloadable",
            b"snapshot executable",
            &["--secret-snapshot-argument"],
            ExtensionSourcePrecedence::Explicit,
        );
        let retained_manifest = snapshot_source.manifest_path.clone();
        let boundary = Arc::new(RecordingReloadBoundary::failing(
            ReloadSourceOperation::CreateStaging,
        ));
        let error = expect_reload_error(
            failure_catalog(snapshot_source, Arc::clone(&boundary))
                .reload_source(&extension_id, &staging),
        );
        assert!(matches!(
            error,
            ReloadSourceError::SnapshotIo {
                operation: "create_staging"
            }
        ));
        assert_only_retained_manifest_was_read(&boundary, &retained_manifest);
        assert_reload_error_is_private(
            &error,
            &[
                "PRIVATE_BOUNDARY_OS_ERROR",
                "secret-snapshot-argument",
                "PRIVATE_LOWER_PRECEDENCE_MANIFEST",
            ],
        );
        assert_staging_is_empty(&staging);

        let publish_source = write_reload_source(
            workspace.path(),
            "snapshot-publish",
            "reloadable",
            b"publish executable",
            &["--secret-publish-argument"],
            ExtensionSourcePrecedence::Explicit,
        );
        let retained_manifest = publish_source.manifest_path.clone();
        let boundary = Arc::new(RecordingReloadBoundary::failing(
            ReloadSourceOperation::Publish,
        ));
        let error = expect_reload_error(
            failure_catalog(publish_source, Arc::clone(&boundary))
                .reload_source(&extension_id, &staging),
        );
        assert!(matches!(
            error,
            ReloadSourceError::SnapshotPublish {
                operation: "publish"
            }
        ));
        assert_only_retained_manifest_was_read(&boundary, &retained_manifest);
        assert_reload_error_is_private(
            &error,
            &[
                "PRIVATE_BOUNDARY_OS_ERROR",
                "--secret-publish-argument",
                "PRIVATE_LOWER_PRECEDENCE_MANIFEST",
            ],
        );
        assert_staging_is_empty(&staging);
    }

    #[cfg(feature = "startup-test-hooks")]
    #[test]
    fn reload_milestones_are_serialized_bounded_and_fail_closed() {
        let control = TempDir::new().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--ignored")
            .arg("--exact")
            .arg("adapters::extension::discovery::tests::reload_source_milestone_logging_helper")
            .arg("--nocapture")
            .env("TOWER_TEST_HELPER_CONTROL_DIR", control.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "real reload milestone helper failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let lines = std::fs::read_to_string(control.path().join("host_reload.jsonl")).unwrap();
        assert_eq!(lines.lines().count(), 32);
        assert_eq!(
            lines
                .lines()
                .filter(|line| *line == r#"{"milestone":"source_read"}"#)
                .count(),
            16
        );
        assert_eq!(
            lines
                .lines()
                .filter(|line| *line == r#"{"milestone":"pin"}"#)
                .count(),
            16
        );

        let not_a_directory = control.path().join("not-a-directory");
        std::fs::write(&not_a_directory, b"occupied").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--ignored")
            .arg("--exact")
            .arg("adapters::extension::discovery::tests::reload_source_logging_failure_helper")
            .arg("--nocapture")
            .env("TOWER_TEST_HELPER_CONTROL_DIR", &not_a_directory)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "real reload must fail closed on a configured recorder error: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(feature = "startup-test-hooks")]
    #[test]
    #[ignore = "subprocess helper for isolated reload milestone environment"]
    fn reload_source_milestone_logging_helper() {
        let control_dir = PathBuf::from(
            std::env::var_os("TOWER_TEST_HELPER_CONTROL_DIR")
                .expect("parent must configure the reload milestone directory"),
        );
        let workspace = TempDir::new().unwrap();
        let staging = workspace.path().join("staging");
        std::fs::create_dir(&staging).unwrap();
        let source = write_reload_source(
            workspace.path(),
            "selected",
            "reloadable",
            b"instrumented executable",
            &["--bounded-argument"],
            ExtensionSourcePrecedence::Explicit,
        );
        let catalog = Arc::new(ExtensionSourceCatalog::new(vec![source]));
        let extension_id = ExtensionId::new("reloadable");

        catalog.discovered_build_id(&extension_id).unwrap();
        assert!(
            !control_dir.join("host_reload.jsonl").exists(),
            "initial generation discovery must not emit reload milestones"
        );

        let mut reloads = Vec::new();
        for _ in 0..16 {
            let catalog = Arc::clone(&catalog);
            let extension_id = extension_id.clone();
            let staging = staging.clone();
            reloads.push(std::thread::spawn(move || {
                let (_, pinned) = catalog.reload_source(&extension_id, &staging).unwrap();
                drop(pinned);
            }));
        }
        for reload in reloads {
            reload.join().unwrap();
        }
    }

    #[cfg(feature = "startup-test-hooks")]
    #[test]
    #[ignore = "subprocess helper for isolated reload milestone environment"]
    fn reload_source_logging_failure_helper() {
        let workspace = TempDir::new().unwrap();
        let staging = workspace.path().join("staging");
        std::fs::create_dir(&staging).unwrap();
        let source = write_reload_source(
            workspace.path(),
            "selected",
            "reloadable",
            b"must not be pinned",
            &[],
            ExtensionSourcePrecedence::Explicit,
        );
        std::fs::remove_file(&source.manifest_path).unwrap();
        let error = expect_reload_error(
            ExtensionSourceCatalog::new(vec![source])
                .reload_source(&ExtensionId::new("reloadable"), &staging),
        );
        assert!(matches!(
            error,
            ReloadSourceError::SnapshotIo {
                operation: "record_milestone"
            }
        ));
        assert_staging_is_empty(&staging);
    }

    // ── RED-1 → GREEN-1: resolve_extension_dirs ───────────────────────────────

    /// CLI arg overrides everything (single dir, replaces search path).
    #[test]
    fn cli_arg_replaces_search_path() {
        let dirs = resolve_extension_dirs(
            Some("/cli/extensions"),
            Some("/env/extensions"),
            Some(PathBuf::from("/xdg/tower/extensions")),
            Path::new("/ws"),
        );
        assert_eq!(dirs, vec![PathBuf::from("/cli/extensions")]);
    }

    /// Env var used when no CLI arg.
    #[test]
    fn env_var_replaces_search_path_when_no_cli_arg() {
        let dirs = resolve_extension_dirs(
            None,
            Some("/env/extensions"),
            Some(PathBuf::from("/xdg/tower/extensions")),
            Path::new("/ws"),
        );
        assert_eq!(dirs, vec![PathBuf::from("/env/extensions")]);
    }

    /// Default: global XDG first, local last.
    #[test]
    fn default_global_first_then_local() {
        let dirs = resolve_extension_dirs(
            None,
            None,
            Some(PathBuf::from("/xdg/tower/extensions")),
            Path::new("/ws"),
        );
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/xdg/tower/extensions"),
                PathBuf::from("/ws/.tower/extensions"),
            ]
        );
    }

    /// Local-only when global unavailable.
    #[test]
    fn local_only_when_global_unavailable() {
        let dirs = resolve_extension_dirs(None, None, None, Path::new("/ws"));
        assert_eq!(dirs, vec![PathBuf::from("/ws/.tower/extensions")]);
    }

    /// Empty strings treated as absent.
    #[test]
    fn empty_strings_treated_as_absent() {
        let dirs = resolve_extension_dirs(
            Some(""),
            Some(""),
            Some(PathBuf::from("/xdg/tower/extensions")),
            Path::new("/ws"),
        );
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/xdg/tower/extensions"),
                PathBuf::from("/ws/.tower/extensions"),
            ]
        );
    }

    // ── RED-2 → GREEN-2: read_manifests_from_dir — happy path ────────────────

    /// Single valid manifest in a scope is returned.
    #[test]
    fn reads_single_valid_manifest() {
        let tmp = TempDir::new().unwrap();
        write_manifest(tmp.path(), "ast", &minimal_manifest_toml("ast", "eager"));

        let mut errors = Vec::new();
        let found = read_manifests_from_dir(tmp.path(), &mut errors);
        assert!(errors.is_empty(), "no errors expected: {errors:?}");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1.name, "ast");
    }

    /// Multiple valid manifests are all returned, sorted by directory name.
    #[test]
    fn reads_multiple_valid_manifests_sorted() {
        let tmp = TempDir::new().unwrap();
        write_manifest(
            tmp.path(),
            "zz_ext",
            &minimal_manifest_toml("zz_ext", "lazy"),
        );
        write_manifest(
            tmp.path(),
            "aa_ext",
            &minimal_manifest_toml("aa_ext", "eager"),
        );

        let mut errors = Vec::new();
        let found = read_manifests_from_dir(tmp.path(), &mut errors);
        assert!(errors.is_empty());
        assert_eq!(found.len(), 2);
        // Sorted alphabetically by directory name.
        assert_eq!(found[0].1.name, "aa_ext");
        assert_eq!(found[1].1.name, "zz_ext");
    }

    /// Missing scope directory returns empty without errors (graceful degradation).
    #[test]
    fn missing_scope_dir_returns_empty_no_error() {
        let mut errors = Vec::new();
        let found = read_manifests_from_dir(Path::new("/nonexistent/dir"), &mut errors);
        assert!(found.is_empty());
        assert!(errors.is_empty(), "missing dir must not produce errors");
    }

    // ── RED-3 → GREEN-3: static manifest read — no spawn ─────────────────────

    /// Manifest is read without touching the executable — the command binary
    /// doesn't need to exist for discovery to succeed.
    #[test]
    fn manifest_read_does_not_require_executable_to_exist() {
        let tmp = TempDir::new().unwrap();
        // Command points to a nonexistent binary.
        let toml = r#"
name = "ghost"
version = "0.1.0"
command = ["/nonexistent/ghost-binary"]
activation = "lazy"
"#;
        write_manifest(tmp.path(), "ghost", toml);

        let mut errors = Vec::new();
        let found = read_manifests_from_dir(tmp.path(), &mut errors);
        assert!(errors.is_empty());
        assert_eq!(
            found.len(),
            1,
            "manifest must load even if binary is absent"
        );
        assert_eq!(found[0].1.name, "ghost");
    }

    // ── RED-4 → GREEN-4: malformed manifest skipped with warning (AC5 / UN2) ─

    /// Malformed TOML is collected into errors and skipped.
    #[test]
    fn malformed_manifest_is_skipped_with_error() {
        let tmp = TempDir::new().unwrap();
        let ext_dir = tmp.path().join("bad");
        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::write(ext_dir.join("extension.toml"), "this = = not toml").unwrap();

        let mut errors = Vec::new();
        let found = read_manifests_from_dir(tmp.path(), &mut errors);
        assert_eq!(found.len(), 0, "malformed manifest must be skipped");
        assert_eq!(errors.len(), 1);
        assert!(
            matches!(errors[0].1, ManifestLoadError::Parse { .. }),
            "must be a Parse error: {:?}",
            errors[0].1
        );
    }

    /// A good extension alongside a malformed one — the good one still loads.
    #[test]
    fn good_extension_loads_despite_malformed_sibling() {
        let tmp = TempDir::new().unwrap();
        write_manifest(tmp.path(), "good", &minimal_manifest_toml("good", "eager"));
        let bad_dir = tmp.path().join("bad");
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(bad_dir.join("extension.toml"), "broken = = =").unwrap();

        let mut errors = Vec::new();
        let found = read_manifests_from_dir(tmp.path(), &mut errors);
        assert_eq!(found.len(), 1, "good extension must still load");
        assert_eq!(found[0].1.name, "good");
        assert_eq!(errors.len(), 1, "exactly one error for the bad manifest");
    }

    // ── RED-5 → GREEN-5: lazy + events rejected (AC3 / UN1) ──────────────────

    /// A `lazy` extension that also subscribes to events is rejected with
    /// `LazyWithEvents` (AC3).
    #[test]
    fn lazy_extension_with_events_is_rejected() {
        let tmp = TempDir::new().unwrap();
        write_manifest(
            tmp.path(),
            "bad_lazy",
            &manifest_with_events("bad_lazy", "lazy"),
        );

        let mut errors = Vec::new();
        let found = read_manifests_from_dir(tmp.path(), &mut errors);
        assert_eq!(found.len(), 0, "lazy+events must be rejected");
        assert_eq!(errors.len(), 1);
        assert!(
            matches!(&errors[0].1, ManifestLoadError::LazyWithEvents { name, .. } if name == "bad_lazy"),
            "must be LazyWithEvents: {:?}",
            errors[0].1
        );
    }

    /// An `eager` extension that subscribes to events is accepted (EV1).
    #[test]
    fn eager_extension_with_events_is_accepted() {
        let tmp = TempDir::new().unwrap();
        write_manifest(
            tmp.path(),
            "watcher",
            &manifest_with_events("watcher", "eager"),
        );

        let mut errors = Vec::new();
        let found = read_manifests_from_dir(tmp.path(), &mut errors);
        assert!(errors.is_empty(), "eager+events must not error: {errors:?}");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1.name, "watcher");
    }

    /// A `lazy` extension with NO events is accepted (default case).
    #[test]
    fn lazy_extension_without_events_is_accepted() {
        let tmp = TempDir::new().unwrap();
        write_manifest(
            tmp.path(),
            "tool_only",
            &minimal_manifest_toml("tool_only", "lazy"),
        );

        let mut errors = Vec::new();
        let found = read_manifests_from_dir(tmp.path(), &mut errors);
        assert!(errors.is_empty());
        assert_eq!(found.len(), 1);
    }

    // ── RED-6 → GREEN-6: decide_shadowing (AC1) ───────────────────────────────

    /// Distinct names → all `Keep`.
    #[test]
    fn distinct_names_all_kept() {
        let entries = vec![(0usize, "ast".to_owned()), (0, "lsp".to_owned())];
        let d = decide_shadowing(&entries);
        assert_eq!(d, vec![Shadow::Keep, Shadow::Keep]);
    }

    /// Local (scope 1) shadows global (scope 0) with the same name (AC1).
    #[test]
    fn local_shadows_global_same_name() {
        let entries = vec![(0usize, "ast".to_owned()), (1, "ast".to_owned())];
        let d = decide_shadowing(&entries);
        assert_eq!(d, vec![Shadow::Overridden, Shadow::Keep]);
    }

    /// Duplicate in the same scope: first wins.
    #[test]
    fn duplicate_in_same_scope_first_wins() {
        let entries = vec![(0usize, "dup".to_owned()), (0, "dup".to_owned())];
        let d = decide_shadowing(&entries);
        assert_eq!(d, vec![Shadow::Keep, Shadow::DuplicateInScope]);
    }

    /// Mixed scopes and duplicates (mirrors the plugin runtime test).
    #[test]
    fn mixed_scopes_and_duplicates() {
        let entries = vec![
            (0usize, "a".to_owned()),
            (0, "b".to_owned()),
            (0, "a".to_owned()), // dup in scope 0
            (1, "a".to_owned()), // local override
            (1, "c".to_owned()),
        ];
        let d = decide_shadowing(&entries);
        assert_eq!(
            d,
            vec![
                Shadow::Overridden, // scope-0 "a" beaten by scope-1 "a"
                Shadow::Keep,       // scope-0 "b" unique
                Shadow::Overridden, // 2nd scope-0 "a" also beaten
                Shadow::Keep,       // scope-1 "a" wins
                Shadow::Keep,       // scope-1 "c" unique
            ]
        );
    }

    // ── RED-7 → GREEN-7: load_extensions_into_registry (integration) ─────────
    // These tests use only fake/in-memory instances, never real spawning.

    use super::super::host_deps::{HostDeps, UnsupportedApplyEditsHost};
    use crate::adapters::formatter::NoOpFormatQueue;
    use crate::adapters::{InMemoryAgentMemoryStorage, InMemoryAstIndex, InMemoryFs, RealFs};
    use crate::ports::AgentMemoryStorageBounds;

    fn make_host_deps() -> HostDeps {
        HostDeps {
            fs: Arc::new(Mutex::new(InMemoryFs::new())),
            ast_index: Arc::new(InMemoryAstIndex::new()),
            format_queue: Arc::new(NoOpFormatQueue),
            apply_edits: Arc::new(UnsupportedApplyEditsHost),
            push_tx: None,
            agent_memory_storage: None,
            agent_memory_namespace: None,
        }
    }

    #[test]
    fn privileged_dependencies_are_attached_only_to_an_admitted_instance() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let bounds = AgentMemoryStorageBounds::try_new(32, 128, 16, 8, 8, 1024, 4)
            .expect("valid storage bounds");
        let mut deps = make_host_deps();
        deps.fs = Arc::new(Mutex::new(RealFs::new(workspace.path())));
        deps.agent_memory_storage = Some(Arc::new(InMemoryAgentMemoryStorage::new(bounds)));
        assert!(deps.agent_memory_namespace.is_none());
        let mut manifest: ExtensionManifest = toml::from_str(include_str!(
            "../../../../../extensions/agent_memory/extension.toml"
        ))
        .unwrap();
        let admitted = super::prepare_manifest_deps(&deps, &manifest).expect("storage granted");
        assert!(admitted.agent_memory_storage.is_some());
        assert!(admitted.agent_memory_namespace.is_some());

        manifest.name = "another_extension".to_owned();
        assert_eq!(
            super::prepare_manifest_deps(&deps, &manifest).err(),
            Some(super::StorageDenial::NotPermitted)
        );
        manifest.capabilities.required.clear();
        let unrelated = super::prepare_manifest_deps(&deps, &manifest).expect("no storage asked");
        assert!(unrelated.agent_memory_storage.is_none());
        assert!(unrelated.agent_memory_namespace.is_none());

        manifest.name = "agent_memory".to_owned();
        assert_eq!(
            super::prepare_manifest_deps(&deps, &manifest).err(),
            Some(super::StorageDenial::NotDeclared)
        );
    }

    // ── Withheld agent memory storage is reported, not spawned ───────────────

    const CAPTURE_STORAGE_DENIAL_ROOT: &str = "TOWER_TEST_STORAGE_DENIAL_CAPTURE_ROOT";
    const CAPTURE_STORAGE_DENIAL_WORKSPACE: &str = "TOWER_TEST_STORAGE_DENIAL_CAPTURE_WORKSPACE";

    fn storage_manifest(name: &str, declares_storage: bool) -> String {
        let capabilities = if declares_storage {
            "[capabilities]\nrequired = [\"agent_memory_storage\"]\n"
        } else {
            ""
        };
        minimal_manifest_toml(name, "lazy")
            + capabilities
            + &tool_declaration("memory_get", "Get memory records", "{}")
    }

    fn storage_host_deps(workspace: &Path) -> HostDeps {
        let bounds = AgentMemoryStorageBounds::try_new(32, 128, 16, 8, 8, 1024, 4)
            .expect("valid storage bounds");
        let mut deps = make_host_deps();
        deps.fs = Arc::new(Mutex::new(RealFs::new(workspace)));
        deps.agent_memory_storage = Some(Arc::new(InMemoryAgentMemoryStorage::new(bounds)));
        deps
    }

    fn load_storage_fixture(
        root: &Path,
        workspace: &Path,
    ) -> crate::domain::extension_host::ExtensionRegistry {
        super::load_extensions_into_registry(
            &[root.to_path_buf()],
            storage_host_deps(workspace),
            Duration::from_secs(5),
            &[],
            &ExtensionInitConfigMap::new(),
        )
    }

    fn invoke_memory_get(
        registry: &crate::domain::extension_host::ExtensionRegistry,
    ) -> crate::domain::extension_host::InvokeError {
        registry
            .invoke(
                "memory_get",
                serde_json::json!({}),
                &crate::domain::NeverCancelled,
            )
            .expect_err("the fixture command does not exist")
    }

    fn assert_storage_denied(
        registry: &crate::domain::extension_host::ExtensionRegistry,
        extension: &str,
        reason: &str,
        detail: &str,
    ) {
        match invoke_memory_get(registry) {
            crate::domain::extension_host::InvokeError::Application(error) => {
                assert_eq!(error.code, -32_008);
                assert_eq!(
                    error.message,
                    format!("extension '{extension}' not loaded: {detail}")
                );
                assert_eq!(
                    error.data,
                    Some(serde_json::json!({
                        "extension": extension,
                        "capability": "agent_memory_storage",
                        "reason": reason,
                    }))
                );
            }
            other => panic!("expected an explicit storage denial, got {other:?}"),
        }
    }

    #[test]
    fn agent_memory_without_its_storage_declaration_reports_the_denial() {
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        write_manifest(
            root.path(),
            "agent_memory",
            &storage_manifest("agent_memory", false),
        );

        let registry = load_storage_fixture(root.path(), workspace.path());

        assert_storage_denied(
            &registry,
            "agent_memory",
            "not_declared",
            "its manifest does not declare the agent_memory_storage capability",
        );
        // The denial is a configuration answer, not a fault: it never quarantines.
        for _ in 0..5 {
            invoke_memory_get(&registry);
        }
        assert_storage_denied(
            &registry,
            "agent_memory",
            "not_declared",
            "its manifest does not declare the agent_memory_storage capability",
        );
    }

    #[test]
    fn another_extension_declaring_agent_memory_storage_reports_the_denial() {
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        write_manifest(root.path(), "notes", &storage_manifest("notes", true));

        let registry = load_storage_fixture(root.path(), workspace.path());

        assert_storage_denied(
            &registry,
            "notes",
            "not_permitted",
            "only the 'agent_memory' extension may use the agent_memory_storage capability",
        );
    }

    #[test]
    fn agent_memory_without_a_workspace_identity_reports_the_denial() {
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let missing = workspace.path().join("removed-workspace");
        write_manifest(
            root.path(),
            "agent_memory",
            &storage_manifest("agent_memory", true),
        );

        let registry = load_storage_fixture(root.path(), &missing);

        assert_storage_denied(
            &registry,
            "agent_memory",
            "workspace_identity_unavailable",
            "the workspace root could not be resolved to derive its agent memory namespace",
        );
    }

    #[test]
    fn agent_memory_granted_storage_is_spawned_normally() {
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        write_manifest(
            root.path(),
            "agent_memory",
            &storage_manifest("agent_memory", true),
        );

        let registry = load_storage_fixture(root.path(), workspace.path());

        // The fixture command does not exist, so a spawn was attempted: the
        // failure is a host fault, not the storage denial.
        assert!(matches!(
            invoke_memory_get(&registry),
            crate::domain::extension_host::InvokeError::Fault(_)
        ));
    }

    #[test]
    fn withheld_agent_memory_storage_is_logged_once_on_stderr() {
        if let (Some(root), Some(workspace)) = (
            std::env::var_os(CAPTURE_STORAGE_DENIAL_ROOT),
            std::env::var_os(CAPTURE_STORAGE_DENIAL_WORKSPACE),
        ) {
            let registry = load_storage_fixture(Path::new(&root), Path::new(&workspace));
            invoke_memory_get(&registry);
            invoke_memory_get(&registry);
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        write_manifest(
            root.path(),
            "agent_memory",
            &storage_manifest("agent_memory", false),
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("adapters::extension::discovery::tests::withheld_agent_memory_storage_is_logged_once_on_stderr")
            .arg("--exact")
            .arg("--nocapture")
            .env(CAPTURE_STORAGE_DENIAL_ROOT, root.path())
            .env(CAPTURE_STORAGE_DENIAL_WORKSPACE, workspace.path())
            .output()
            .expect("stderr-capture child test must run");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "child failed:\n{stderr}");
        let warning = format!(
            "tower: warning: extension 'agent_memory' not loaded from {}: its manifest does not \
             declare the agent_memory_storage capability",
            root.path().join("agent_memory").display()
        );
        assert_eq!(
            stderr.lines().filter(|line| *line == warning).count(),
            1,
            "{stderr}"
        );
    }

    use super::super::timeout_test_support::{assert_timeout_after, timeout_manifest};

    #[test]
    fn discovery_preserves_absent_and_explicit_extension_request_budgets() {
        let absent = super::ExtensionRequestTimeouts::with_lint(None, None);
        assert_eq!(absent.for_extension("ast"), None);
        assert_eq!(absent.for_extension("lint"), None);

        let host = Duration::from_secs(17);
        let lint = Duration::from_secs(23);
        let configured = super::ExtensionRequestTimeouts::with_lint(Some(host), Some(lint));
        assert_eq!(configured.for_extension("ast"), Some(host));
        assert_eq!(configured.for_extension("lint"), Some(lint));

        let inherited_lint = super::ExtensionRequestTimeouts::default_only(Some(host));
        assert_eq!(inherited_lint.for_extension("lint"), Some(host));
    }

    #[test]
    fn lint_deadline_override_reaches_eager_and_lazy_instances() {
        let deadline = Duration::from_millis(300);
        for activation in ["eager", "lazy"] {
            let extensions = TempDir::new().unwrap();
            write_manifest(
                extensions.path(),
                "lint",
                &timeout_manifest("lint", activation),
            );
            let mut instances = Vec::new();
            let started = Instant::now();
            super::load_extensions_with_register_cancellable_with_timeouts(
                &[extensions.path().to_path_buf()],
                &[],
                make_host_deps(),
                super::ExtensionRequestTimeouts::with_lint(Duration::from_millis(80), deadline),
                &[],
                &ExtensionInitConfigMap::new(),
                None,
                |instance, _, _| instances.push(instance),
            );

            if activation == "eager" {
                assert_eq!(
                    instances.len(),
                    1,
                    "failed eager spawn must retain its public failure contract"
                );
                assert!(started.elapsed() >= Duration::from_millis(240));
            } else {
                assert_eq!(instances.len(), 1);
                assert_timeout_after(&mut instances[0], Duration::from_millis(240));
            }
        }
    }

    #[test]
    fn lint_deadline_override_survives_lazy_restart() {
        let extensions = TempDir::new().unwrap();
        write_manifest(extensions.path(), "lint", &timeout_manifest("lint", "lazy"));
        let mut instances = Vec::new();
        super::load_extensions_with_register_cancellable_with_timeouts(
            &[extensions.path().to_path_buf()],
            &[],
            make_host_deps(),
            super::ExtensionRequestTimeouts::with_lint(
                Duration::from_millis(80),
                Duration::from_millis(300),
            ),
            &[],
            &ExtensionInitConfigMap::new(),
            None,
            |instance, _, _| instances.push(instance),
        );

        assert_timeout_after(&mut instances[0], Duration::from_millis(240));
        std::thread::sleep(Duration::from_millis(120));
        assert_timeout_after(&mut instances[0], Duration::from_millis(240));
    }

    #[test]
    fn lint_deadline_override_skips_disabled_lint_candidate() {
        let extensions = TempDir::new().unwrap();
        write_manifest(extensions.path(), "lint", &timeout_manifest("lint", "lazy"));
        write_manifest(
            extensions.path(),
            "other",
            &timeout_manifest("other", "lazy"),
        );
        let mut registered = Vec::new();

        super::load_extensions_with_register_cancellable_with_timeouts(
            &[extensions.path().to_path_buf()],
            &[],
            make_host_deps(),
            super::ExtensionRequestTimeouts::with_lint(
                Duration::from_millis(80),
                Duration::from_millis(300),
            ),
            &["lint".to_owned()],
            &ExtensionInitConfigMap::new(),
            None,
            |_, name, _| registered.push(name.to_owned()),
        );

        assert_eq!(registered, vec!["other"]);
    }

    #[test]
    fn lint_deadline_override_applies_only_to_post_shadowing_winner() {
        let global_extensions = TempDir::new().unwrap();
        let local_extensions = TempDir::new().unwrap();
        write_manifest(
            global_extensions.path(),
            "lint",
            &timeout_manifest("lint", "eager"),
        );
        write_manifest(
            local_extensions.path(),
            "lint",
            &timeout_manifest("lint", "lazy"),
        );
        let mut instances = Vec::new();

        super::load_extensions_with_register_cancellable_with_timeouts(
            &[
                global_extensions.path().to_path_buf(),
                local_extensions.path().to_path_buf(),
            ],
            &[],
            make_host_deps(),
            super::ExtensionRequestTimeouts::with_lint(
                Duration::from_millis(80),
                Duration::from_millis(300),
            ),
            &[],
            &ExtensionInitConfigMap::new(),
            None,
            |instance, name, _| instances.push((name.to_owned(), instance)),
        );

        assert_eq!(
            instances.len(),
            1,
            "only the local lint candidate may register"
        );
        assert_eq!(instances[0].0, "lint");
        assert_timeout_after(&mut instances[0].1, Duration::from_millis(240));
    }

    #[test]
    fn lint_deadline_override_honors_cancellation_before_discovery_and_registration() {
        let extensions = TempDir::new().unwrap();
        write_manifest(
            extensions.path(),
            "lint",
            &timeout_manifest("lint", "eager"),
        );
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let mut registered = Vec::new();

        super::load_extensions_with_register_cancellable_with_timeouts(
            &[extensions.path().to_path_buf()],
            &[],
            make_host_deps(),
            super::ExtensionRequestTimeouts::with_lint(
                Duration::from_millis(80),
                Duration::from_millis(300),
            ),
            &[],
            &ExtensionInitConfigMap::new(),
            Some(&cancelled),
            |_, name, _| registered.push(name.to_owned()),
        );

        assert!(
            registered.is_empty(),
            "cancelled discovery must not register extensions"
        );
    }

    /// AC4: disabled extension is not registered.
    #[test]
    fn disabled_extension_is_not_registered() {
        // Use manifests that declare tools so we can verify presence/absence via
        // declared_tools() — lazy extensions are wrapped in a supervisor (not
        // spawned), so this is safe in a pure unit test.
        let tmp = TempDir::new().unwrap();
        let toml_ast = r#"
name = "ast"
version = "0.1.0"
command = ["/nonexistent/ast-bin"]
activation = "lazy"

[[tools]]
name = "outline"
description = "Outline"
schema_json = "{}"
"#;
        let toml_lsp = r#"
name = "lsp"
version = "0.1.0"
command = ["/nonexistent/lsp-bin"]
activation = "lazy"

[[tools]]
name = "diagnostics"
description = "Diagnostics"
schema_json = "{}"
"#;
        write_manifest(tmp.path(), "ast", toml_ast);
        write_manifest(tmp.path(), "lsp", toml_lsp);

        let dirs = vec![tmp.path().to_owned()];
        let registry = super::load_extensions_into_registry(
            &dirs,
            make_host_deps(),
            std::time::Duration::from_secs(1),
            &["ast".to_owned()], // disable "ast"
            &ExtensionInitConfigMap::new(),
        );

        let tools = registry.declared_tools();
        assert_eq!(tools.len(), 1, "only lsp should be registered");
        assert_eq!(tools[0].1.name, "diagnostics", "lsp's tool must be present");

        // Verify ast is not present.
        for (_, tool) in &tools {
            assert_ne!(tool.name, "outline", "ast must be disabled");
        }
    }

    /// AC1 (shadowing): local extension shadows global one of the same name.
    #[test]
    fn local_extension_shadows_global_same_name() {
        // global scope (scope 0): "ast" with tool "outline_v1"
        // local scope (scope 1): "ast" with tool "outline_v2"
        // Result: only "outline_v2" (local) is registered.
        let global_tmp = TempDir::new().unwrap();
        let local_tmp = TempDir::new().unwrap();

        let global_ast = r#"
name = "ast"
version = "0.1.0"
command = ["/nonexistent/ast-global"]
activation = "lazy"

[[tools]]
name = "outline_v1"
description = "Global outline"
schema_json = "{}"
"#;
        let local_ast = r#"
name = "ast"
version = "0.1.0"
command = ["/nonexistent/ast-local"]
activation = "lazy"

[[tools]]
name = "outline_v2"
description = "Local outline"
schema_json = "{}"
"#;
        write_manifest(global_tmp.path(), "ast", global_ast);
        write_manifest(local_tmp.path(), "ast", local_ast);

        let dirs = vec![global_tmp.path().to_owned(), local_tmp.path().to_owned()];
        let registry = super::load_extensions_into_registry(
            &dirs,
            make_host_deps(),
            std::time::Duration::from_secs(1),
            &[],
            &ExtensionInitConfigMap::new(),
        );

        let tools = registry.declared_tools();
        assert_eq!(tools.len(), 1, "only local ast should be registered");
        assert_eq!(
            tools[0].1.name, "outline_v2",
            "local (higher-scope) extension must win"
        );
    }

    /// AC5 (malformed manifest skipped): good extensions still load despite malformed neighbor.
    #[test]
    fn malformed_manifest_skipped_others_load() {
        let tmp = TempDir::new().unwrap();
        // Good extension.
        let good_toml = r#"
name = "good"
version = "0.1.0"
command = ["/nonexistent/good"]
activation = "lazy"

[[tools]]
name = "do_thing"
description = "Does a thing"
schema_json = "{}"
"#;
        write_manifest(tmp.path(), "good", good_toml);
        // Malformed extension.
        let bad_dir = tmp.path().join("bad");
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(bad_dir.join("extension.toml"), "broken = = =").unwrap();

        let dirs = vec![tmp.path().to_owned()];
        let registry = super::load_extensions_into_registry(
            &dirs,
            make_host_deps(),
            std::time::Duration::from_secs(1),
            &[],
            &ExtensionInitConfigMap::new(),
        );

        let tools = registry.declared_tools();
        assert_eq!(
            tools.len(),
            1,
            "good extension must load despite malformed sibling"
        );
        assert_eq!(tools[0].1.name, "do_thing");
    }

    const CAPTURE_WARNINGS_ROOT: &str = "TOWER_TEST_INVALID_DECLARATION_CAPTURE_WARNINGS_ROOT";

    fn tool_declaration(name: &str, description: &str, schema: &str) -> String {
        format!(
            "[[tools]]\nname = {name:?}\ndescription = {description:?}\nschema_json = {schema:?}\n"
        )
    }

    fn install_declaration_fixtures(root: &Path) -> Vec<(&'static str, ManifestValidationError)> {
        let duplicate = tool_declaration("duplicate_tool", "Duplicate", "{}");
        let cases = [
            (
                "a-empty-name",
                tool_declaration("", "Empty name", "{}"),
                ManifestValidationError::EmptyToolName,
            ),
            (
                "b-empty-description",
                tool_declaration("empty_description", "", "{}"),
                ManifestValidationError::EmptyToolDescription {
                    name: "empty_description".into(),
                },
            ),
            (
                "c-malformed-schema",
                tool_declaration(
                    "malformed_schema",
                    "Malformed schema",
                    "PRIVATE_SCHEMA_SENTINEL",
                ),
                ManifestValidationError::InvalidInputSchema {
                    name: "malformed_schema".into(),
                },
            ),
            (
                "d-non-object-schema",
                tool_declaration("non_object_schema", "Non-object schema", "[]"),
                ManifestValidationError::InvalidInputSchema {
                    name: "non_object_schema".into(),
                },
            ),
            (
                "e-duplicate-name",
                duplicate.repeat(2),
                ManifestValidationError::DuplicateToolName {
                    name: "duplicate_tool".into(),
                },
            ),
        ];
        let valid = minimal_manifest_toml("valid", "lazy")
            + &tool_declaration("valid_tool", "Valid tool", "{}");
        write_manifest(root, "z-valid", &valid);
        cases
            .into_iter()
            .map(|(dir, declarations, error)| {
                write_manifest(
                    root,
                    dir,
                    &(minimal_manifest_toml(dir, "lazy") + &declarations),
                );
                (dir, error)
            })
            .collect()
    }

    fn assert_declaration_error(
        error: &ManifestLoadError,
        manifest: &Path,
        expected: &ManifestValidationError,
    ) {
        let ManifestLoadError::InvalidDeclaration { path, source } = error else {
            panic!(
                "expected InvalidDeclaration for {}, got {error:?}",
                manifest.display()
            );
        };
        assert_eq!(path, manifest);
        assert_eq!(source, expected);
        assert_eq!(
            error.to_string(),
            format!("invalid declaration {}: {expected}", manifest.display())
        );
        let chained_source = std::error::Error::source(error)
            .and_then(|source| source.downcast_ref::<ManifestValidationError>());
        assert_eq!(chained_source, Some(expected));
    }

    fn capture_registration_warnings(root: &Path) -> String {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(
                "adapters::extension::discovery::tests::invalid_tool_declarations_are_not_registered",
            )
            .arg("--exact")
            .arg("--nocapture")
            .env(CAPTURE_WARNINGS_ROOT, root)
            .output()
            .expect("warning-capture child test must run");
        assert!(
            output.status.success(),
            "warning-capture child failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        String::from_utf8(output.stderr).unwrap()
    }

    #[test]
    fn invalid_tool_declarations_are_not_registered() {
        if let Some(root) = std::env::var_os(CAPTURE_WARNINGS_ROOT) {
            let registry = super::load_extensions_into_registry(
                &[PathBuf::from(root)],
                make_host_deps(),
                std::time::Duration::from_secs(1),
                &[],
                &ExtensionInitConfigMap::new(),
            );
            let tools = registry.declared_tools();
            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0].0.as_str(), "valid");
            assert_eq!(tools[0].1.name, "valid_tool");
            return;
        }

        let tmp = TempDir::new().unwrap();
        let cases = install_declaration_fixtures(tmp.path());
        let mut errors = Vec::new();
        let found = read_manifests_from_dir(tmp.path(), &mut errors);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1.name, "valid");
        assert_eq!(errors.len(), cases.len());

        let mut expected_warnings = String::new();
        for ((dir, expected), (extension_dir, error)) in cases.iter().zip(&errors) {
            assert_eq!(extension_dir, &tmp.path().join(dir));
            let manifest = extension_dir.join("extension.toml");
            assert_declaration_error(error, &manifest, expected);
            expected_warnings.push_str(&format!(
                "tower: warning — skipping extension: invalid declaration {}: {expected}\n",
                manifest.display()
            ));
        }
        let captured_warnings = capture_registration_warnings(tmp.path());
        assert_eq!(captured_warnings, expected_warnings);
        assert!(!captured_warnings.contains("PRIVATE_SCHEMA_SENTINEL"));
        assert!(!captured_warnings.contains("schema_json"));
        assert!(!captured_warnings.contains("expected value"));
    }

    /// AC3: lazy+events extension is rejected (never registered).
    #[test]
    fn lazy_with_events_is_rejected_and_not_registered() {
        let tmp = TempDir::new().unwrap();
        let bad_toml = r#"
name = "bad_lazy"
version = "0.1.0"
command = ["/nonexistent/bad"]
activation = "lazy"

[[tools]]
name = "a_tool"
description = "A tool"
schema_json = "{}"

[events]
subscribe = ["event/fileChanged"]
"#;
        write_manifest(tmp.path(), "bad_lazy", bad_toml);

        let dirs = vec![tmp.path().to_owned()];
        let registry = super::load_extensions_into_registry(
            &dirs,
            make_host_deps(),
            std::time::Duration::from_secs(1),
            &[],
            &ExtensionInitConfigMap::new(),
        );

        let tools = registry.declared_tools();
        assert!(
            tools.is_empty(),
            "lazy+events extension must not be registered: {tools:?}"
        );
    }

    /// Missing scope directory is silently skipped — registry is empty but no panic.
    #[test]
    fn missing_scope_dir_yields_empty_registry() {
        let dirs = vec![PathBuf::from("/nonexistent/extensions/dir")];
        let registry = super::load_extensions_into_registry(
            &dirs,
            make_host_deps(),
            std::time::Duration::from_secs(1),
            &[],
            &ExtensionInitConfigMap::new(),
        );
        assert!(
            registry.declared_tools().is_empty(),
            "missing scope must yield empty registry"
        );
    }

    fn write_shell_script(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
    }

    fn eager_manifest_toml(name: &str, script: &Path) -> String {
        format!(
            r#"name = "{name}"
version = "0.1.0"
command = ["/bin/sh", "{}"]
activation = "eager"

[[tools]]
name = "declared_before_spawn"
description = "Declared before spawn"
schema_json = "{{}}"
"#,
            script.display()
        )
    }

    #[test]
    fn discovery_tests_prove_debug_is_filtered_before_spawn_when_parsed_debug_config_is_empty() {
        let tmp = TempDir::new().unwrap();
        let script = tmp.path().join("debug-spawn-marker.sh");
        let marker = tmp.path().join("debug-was-spawned");
        write_shell_script(
            &script,
            &format!(
                "touch '{}'\nprintf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{{\"type\":\"Initialized\",\"data\":{{\"tools\":[],\"events\":[],\"capabilities\":[]}}}}}}'\n",
                marker.display()
            ),
        );
        write_manifest(tmp.path(), "debug", &eager_manifest_toml("debug", &script));

        let registry = super::load_extensions_into_registry(
            &[tmp.path().to_owned()],
            make_host_deps(),
            std::time::Duration::from_secs(1),
            &[],
            &ExtensionInitConfigMap::new(),
        );

        assert!(
            !marker.exists(),
            "debug must be filtered before spawn when parsed debug config is empty"
        );
        assert!(
            registry.declared_tools().is_empty(),
            "debug tools must not be declared when parsed debug config is empty"
        );
    }

    #[test]
    fn extension_supervisor_new_and_sidecar_host_adapter_spawn_receive_per_extension_initialize_config_only_for_debug_extension()
     {
        let tmp = TempDir::new().unwrap();
        let debug_script = tmp.path().join("debug-requires-config.sh");
        write_shell_script(
            &debug_script,
            r#"read -r line
case "$line" in
  *'"extension_config"'*'"lldb-dap"'*) ;;
  *) printf '%s\n' '{"jsonrpc":"2.0","id":0,"error":{"code":-32602,"message":"debug initialize config missing"}}'; exit 0 ;;
esac
printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{"type":"Initialized","data":{"tools":[{"name":"debug_config_seen","description":"debug config seen","schema_json":"{}"}],"events":[],"capabilities":[]}}}'
"#,
        );
        let other_script = tmp.path().join("other-rejects-config.sh");
        write_shell_script(
            &other_script,
            r#"read -r line
case "$line" in
  *'"extension_config"'*) printf '%s\n' '{"jsonrpc":"2.0","id":0,"error":{"code":-32602,"message":"non-debug extension received config"}}'; exit 0 ;;
esac
printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{"type":"Initialized","data":{"tools":[{"name":"other_no_config","description":"other no config","schema_json":"{}"}],"events":[],"capabilities":[]}}}'
"#,
        );
        write_manifest(
            tmp.path(),
            "debug",
            &eager_manifest_toml("debug", &debug_script),
        );
        write_manifest(
            tmp.path(),
            "lsp",
            &eager_manifest_toml("lsp", &other_script),
        );
        let mut init_configs = ExtensionInitConfigMap::new();
        init_configs.insert(
            "debug".to_owned(),
            serde_json::json!({"languages": {"rust": {"command": "lldb-dap"}}}),
        );

        let registry = super::load_extensions_into_registry(
            &[tmp.path().to_owned()],
            make_host_deps(),
            std::time::Duration::from_secs(1),
            &[],
            &init_configs,
        );

        let tool_names = registry
            .declared_tools()
            .into_iter()
            .map(|(_, tool)| tool.name)
            .collect::<Vec<_>>();
        assert!(
            tool_names.iter().any(|name| name == "debug_config_seen"),
            "debug extension must receive its initialize config; got {tool_names:?}"
        );
        assert!(
            tool_names.iter().any(|name| name == "other_no_config"),
            "non-debug extensions must receive None for initialize config; got {tool_names:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn lsp_initialization_payload_is_forwarded_only_to_the_lsp_extension() {
        for activation in ["eager", "lazy"] {
            let tmp = TempDir::new().unwrap();
            let lsp_capture = tmp.path().join(format!("lsp-{activation}.json"));
            let other_capture = tmp.path().join(format!("other-{activation}.json"));
            for (name, capture) in [("lsp", &lsp_capture), ("other", &other_capture)] {
                let script = tmp.path().join(format!("{name}-{activation}.sh"));
                write_shell_script(
                    &script,
                    &format!(
                        "read -r line\nprintf '%s' \"$line\" > '{}'\nprintf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{{\"type\":\"Initialized\",\"data\":{{\"tools\":[{{\"name\":\"{name}_{activation}_probe\",\"description\":\"probe\",\"schema_json\":\"{{}}\"}}],\"events\":[],\"capabilities\":[]}}}}}}'\nwhile read -r request; do\n  case \"$request\" in\n    *'\"method\":\"invokeTool\"'*) printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"type\":\"ToolResult\",\"data\":{{\"ok\":true}}}}}}' ;;\n    *'\"method\":\"shutdown\"'*) printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{{\"type\":\"ShutdownAck\"}}}}'; exit 0 ;;\n  esac\ndone\n",
                        capture.display()
                    ),
                );
                write_manifest(
                    tmp.path(),
                    name,
                    &format!(
                        "name = \"{name}\"\nversion = \"0.1.0\"\ncommand = [\"/bin/sh\", \"{}\"]\nactivation = \"{activation}\"\n\n[[tools]]\nname = \"{name}_{activation}_probe\"\ndescription = \"probe\"\nschema_json = \"{{}}\"\n",
                        script.display()
                    ),
                );
            }
            let expected = serde_json::json!({
                "servers": {"rust": {"command": "rust-analyzer", "extensions": ["rs"], "args": []}},
                "idle_timeout_secs": 45,
                "diagnostics_timeout_secs": 4,
            });
            let init_configs = ExtensionInitConfigMap::from([("lsp".to_owned(), expected.clone())]);
            let registry = super::load_extensions_into_registry(
                &[tmp.path().to_owned()],
                make_host_deps(),
                Duration::from_secs(5),
                &[],
                &init_configs,
            );
            if activation == "lazy" {
                registry
                    .invoke(
                        "lsp_lazy_probe",
                        serde_json::json!({}),
                        &crate::domain::NeverCancelled,
                    )
                    .expect("lazy LSP extension starts");
                registry
                    .invoke(
                        "other_lazy_probe",
                        serde_json::json!({}),
                        &crate::domain::NeverCancelled,
                    )
                    .expect("lazy unrelated extension starts");
            }

            let lsp_initialize: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(&lsp_capture).expect("LSP initialize captured"),
            )
            .unwrap();
            let other_initialize: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(&other_capture).expect("other initialize captured"),
            )
            .unwrap();
            assert_eq!(lsp_initialize["params"]["extension_config"], expected);
            assert!(
                other_initialize["params"].get("extension_config").is_none(),
                "unrelated extension received LSP config: {other_initialize}"
            );
        }
    }

    #[cfg(unix)]
    const LINKED_WARNING_CAPTURE_ROOT: &str = "TOWER_TEST_LINKED_WARNING_CAPTURE_ROOT";
    #[cfg(unix)]
    const LINKED_CANCELLATION_CAPTURE_ROOT: &str = "TOWER_TEST_LINKED_CANCELLATION_CAPTURE_ROOT";

    #[cfg(unix)]
    fn linked_manifest(name: &str, tool: &str, activation: &str, command: &str) -> String {
        format!(
            "protocol_version = 1\nname = {name:?}\nversion = \"0.1.0\"\ncommand = [{command:?}]\nactivation = {activation:?}\n\n[[tools]]\nname = {tool:?}\ndescription = \"linked fixture tool\"\nschema_json = \"{{}}\"\n"
        )
    }

    #[cfg(unix)]
    fn write_linked_package(root: &Path, name: &str, tool: &str, activation: &str, script: &str) {
        use std::os::unix::fs::PermissionsExt;

        std::fs::create_dir_all(root).unwrap();
        std::fs::write(
            root.join("extension.toml"),
            linked_manifest(name, tool, activation, "sidecar"),
        )
        .unwrap();
        let executable = root.join("sidecar");
        std::fs::write(&executable, script).unwrap();
        let mut permissions = std::fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(executable, permissions).unwrap();
    }

    #[cfg(unix)]
    fn installed_manifest(name: &str, tool: &str) -> String {
        minimal_manifest_toml(name, "lazy")
            + &tool_declaration(tool, "installed fixture tool", "{}")
    }

    #[cfg(unix)]
    fn load_linked_for_test(
        dirs: &[PathBuf],
        linked_roots: &[PathBuf],
        disabled: &[String],
        cancelled: Option<&std::sync::atomic::AtomicBool>,
    ) -> Vec<(
        String,
        PathBuf,
        Box<dyn crate::domain::extension_host::ExtensionInstance>,
    )> {
        let mut registered = Vec::new();
        super::load_extensions_with_register_cancellable(
            dirs,
            linked_roots,
            make_host_deps(),
            Duration::from_secs(2),
            disabled,
            &ExtensionInitConfigMap::new(),
            cancelled,
            |instance, name, root| {
                registered.push((name.to_owned(), root.to_path_buf(), instance));
            },
        );
        registered
    }

    #[cfg(unix)]
    #[test]
    fn valid_linked_package_is_loaded_without_changing_installed_discovery() {
        let fixture = TempDir::new().unwrap();
        let installed = fixture.path().join("installed");
        write_manifest(
            &installed,
            "installed",
            &installed_manifest("installed", "installed_tool"),
        );

        let links = fixture.path().join("links");
        let first = links.join("first");
        let second = links.join("second");
        let unlisted_sibling = links.join("unlisted-sibling");
        for (root, name, tool) in [
            (&first, "first", "first_tool"),
            (&second, "second", "second_tool"),
            (&unlisted_sibling, "unlisted", "unlisted_tool"),
        ] {
            write_linked_package(root, name, tool, "lazy", "#!/bin/sh\nexit 0\n");
        }

        let registered = load_linked_for_test(
            std::slice::from_ref(&installed),
            &[second.clone(), first.clone()],
            &[],
            None,
        );
        let observed = registered
            .iter()
            .map(|(name, root, _)| (name.as_str(), root.as_path()))
            .collect::<Vec<_>>();

        assert_eq!(
            observed,
            vec![
                ("installed", installed.join("installed").as_path()),
                ("second", second.canonicalize().unwrap().as_path()),
                ("first", first.canonicalize().unwrap().as_path()),
            ]
        );
        assert!(
            registered.iter().all(|(name, _, _)| name != "unlisted"),
            "linked discovery must not scan siblings of configured package roots"
        );
    }

    #[cfg(unix)]
    fn invalid_link_roots(base: &Path) -> Vec<PathBuf> {
        let mut explicit_dot = base.as_os_str().to_os_string();
        explicit_dot.push("/./valid-contained");
        vec![
            PathBuf::from("PRIVATE_RELATIVE_LINK_SENTINEL"),
            PathBuf::from(explicit_dot),
            base.join("PRIVATE_MISSING_ROOT_SENTINEL"),
            base.join("dangling-root-link"),
            base.join("root-alias"),
            base.join("not-a-directory"),
            base.join("missing-manifest"),
            base.join("missing-executable"),
            base.join("dangling-executable"),
            base.join("manifest-escape"),
            base.join("absolute-executable"),
            base.join("traversing-executable"),
            base.join("escaping-executable"),
            base.join("valid-contained"),
            base.join("malformed-manifest"),
            base.join("identity-conflict"),
            base.join("tool-conflict"),
            base.join("valid-sibling"),
            base.join("earlier-link-conflict"),
        ]
    }

    #[cfg(unix)]
    fn install_invalid_link_fixtures(base: &Path) -> PathBuf {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let installed = base.join("installed");
        write_manifest(
            &installed,
            "installed",
            &installed_manifest("installed", "installed_tool"),
        );
        write_manifest(&installed, "ast", &installed_manifest("ast", "get_outline"));

        let contained = base.join("valid-contained");
        std::fs::create_dir_all(&contained).unwrap();
        std::fs::write(
            contained.join("extension.toml"),
            linked_manifest("contained", "contained_tool", "lazy", "sidecar"),
        )
        .unwrap();
        let real_executable = contained.join("real-sidecar");
        std::fs::write(&real_executable, "#!/bin/sh\nexit 0\n").unwrap();
        let mut permissions = std::fs::metadata(&real_executable).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&real_executable, permissions).unwrap();
        symlink("real-sidecar", contained.join("sidecar")).unwrap();

        symlink(
            base.join("PRIVATE_DANGLING_TARGET"),
            base.join("dangling-root-link"),
        )
        .unwrap();
        symlink(&contained, base.join("root-alias")).unwrap();
        std::fs::write(base.join("not-a-directory"), "not a directory").unwrap();
        std::fs::create_dir(base.join("missing-manifest")).unwrap();

        let missing_executable = base.join("missing-executable");
        std::fs::create_dir(&missing_executable).unwrap();
        std::fs::write(
            missing_executable.join("extension.toml"),
            linked_manifest("missing_executable", "missing_tool", "lazy", "sidecar"),
        )
        .unwrap();

        let dangling_executable = base.join("dangling-executable");
        std::fs::create_dir(&dangling_executable).unwrap();
        std::fs::write(
            dangling_executable.join("extension.toml"),
            linked_manifest("dangling_executable", "dangling_tool", "lazy", "sidecar"),
        )
        .unwrap();
        symlink(
            base.join("PRIVATE_DANGLING_EXECUTABLE_TARGET"),
            dangling_executable.join("sidecar"),
        )
        .unwrap();

        let manifest_escape = base.join("manifest-escape");
        std::fs::create_dir(&manifest_escape).unwrap();
        let escaped_manifest = base.join("PRIVATE_ESCAPED_MANIFEST.toml");
        std::fs::write(
            &escaped_manifest,
            linked_manifest("escaped_manifest", "escaped_tool", "lazy", "sidecar"),
        )
        .unwrap();
        symlink(&escaped_manifest, manifest_escape.join("extension.toml")).unwrap();

        for (directory, name, command) in [
            ("absolute-executable", "absolute", "/bin/sh"),
            ("traversing-executable", "traversing", "../outside-sidecar"),
        ] {
            let root = base.join(directory);
            std::fs::create_dir(&root).unwrap();
            std::fs::write(
                root.join("extension.toml"),
                linked_manifest(name, "unsafe_tool", "lazy", command),
            )
            .unwrap();
        }

        let outside = base.join("PRIVATE_OUTSIDE_EXECUTABLE_SENTINEL");
        std::fs::write(&outside, "#!/bin/sh\nexit 0\n").unwrap();
        let mut permissions = std::fs::metadata(&outside).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&outside, permissions).unwrap();
        let escaping = base.join("escaping-executable");
        std::fs::create_dir(&escaping).unwrap();
        std::fs::write(
            escaping.join("extension.toml"),
            linked_manifest("escaping", "escaping_tool", "lazy", "sidecar"),
        )
        .unwrap();
        symlink(&outside, escaping.join("sidecar")).unwrap();

        let malformed = base.join("malformed-manifest");
        std::fs::create_dir(&malformed).unwrap();
        std::fs::write(
            malformed.join("extension.toml"),
            "PRIVATE_MANIFEST_SENTINEL = = =",
        )
        .unwrap();

        write_linked_package(
            &base.join("identity-conflict"),
            "installed",
            "other_tool",
            "lazy",
            "#!/bin/sh\nexit 0\n",
        );
        write_linked_package(
            &base.join("tool-conflict"),
            "ast_get",
            "outline",
            "lazy",
            "#!/bin/sh\nexit 0\n",
        );
        write_linked_package(
            &base.join("valid-sibling"),
            "survivor",
            "survivor_tool",
            "lazy",
            "#!/bin/sh\nexit 0\n",
        );
        write_linked_package(
            &base.join("earlier-link-conflict"),
            "survivor",
            "later_tool",
            "lazy",
            "#!/bin/sh\nexit 0\n",
        );
        installed
    }

    #[cfg(unix)]
    #[test]
    fn invalid_linked_package_is_isolated_without_changing_installed_discovery() {
        if let Some(base) = std::env::var_os(LINKED_WARNING_CAPTURE_ROOT) {
            let base = PathBuf::from(base);
            let installed = base.join("installed");
            let registered = load_linked_for_test(
                std::slice::from_ref(&installed),
                &invalid_link_roots(&base),
                &[],
                None,
            );
            let names = registered
                .iter()
                .map(|(name, _, _)| name.as_str())
                .collect::<Vec<_>>();
            assert!(names.contains(&"installed"));
            assert!(names.contains(&"ast"));
            assert!(names.contains(&"contained"));
            assert!(names.contains(&"survivor"));
            return;
        }

        let fixture = TempDir::new().unwrap();
        let installed = install_invalid_link_fixtures(fixture.path());
        let roots = invalid_link_roots(fixture.path());
        let canonical_contained = fixture
            .path()
            .join("valid-contained")
            .canonicalize()
            .unwrap();
        assert_eq!(
            roots[1].components().collect::<Vec<_>>(),
            canonical_contained.components().collect::<Vec<_>>()
        );
        assert_ne!(roots[1].as_os_str(), canonical_contained.as_os_str());
        assert_ne!(
            roots[4].as_os_str(),
            roots[4].canonicalize().unwrap().as_os_str()
        );

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(
                "adapters::extension::discovery::tests::invalid_linked_package_is_isolated_without_changing_installed_discovery",
            )
            .arg("--exact")
            .arg("--nocapture")
            .env(LINKED_WARNING_CAPTURE_ROOT, fixture.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "linked-warning child failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let expected = [
            (0, "unsafe-path"),
            (1, "unsafe-path"),
            (2, "stale-path"),
            (3, "stale-path"),
            (4, "unsafe-path"),
            (5, "stale-path"),
            (6, "invalid-package"),
            (7, "invalid-package"),
            (8, "invalid-package"),
            (9, "unsafe-path"),
            (10, "unsafe-path"),
            (11, "unsafe-path"),
            (12, "unsafe-path"),
            (14, "invalid-package"),
            (15, "identity-conflict"),
            (16, "tool-conflict"),
            (18, "identity-conflict"),
        ]
        .into_iter()
        .map(|(index, code)| {
            format!("tower: warning — skipping linked extension entry {index} [{code}]\n")
        })
        .collect::<String>();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(stderr, expected);
        for secret in [
            "PRIVATE_RELATIVE_LINK_SENTINEL",
            "PRIVATE_MISSING_ROOT_SENTINEL",
            "PRIVATE_DANGLING_TARGET",
            "PRIVATE_DANGLING_EXECUTABLE_TARGET",
            "PRIVATE_ESCAPED_MANIFEST",
            "PRIVATE_OUTSIDE_EXECUTABLE_SENTINEL",
            "PRIVATE_MANIFEST_SENTINEL",
            installed.to_str().unwrap(),
        ] {
            assert!(
                !stderr.contains(secret),
                "warning leaked {secret:?}: {stderr}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn installed_winners_and_explicit_overrides_take_priority_over_links() {
        let fixture = TempDir::new().unwrap();
        let installed = fixture.path().join("installed");
        write_manifest(
            &installed,
            "ast",
            &installed_manifest("ast", "installed_outline"),
        );
        let conflicting_link = fixture.path().join("linked-ast");
        write_linked_package(
            &conflicting_link,
            "ast",
            "linked_outline",
            "lazy",
            "#!/bin/sh\nexit 0\n",
        );
        let independent_link = fixture.path().join("linked-independent");
        write_linked_package(
            &independent_link,
            "linked",
            "linked_tool",
            "lazy",
            "#!/bin/sh\nexit 0\n",
        );

        let installed_first = load_linked_for_test(
            std::slice::from_ref(&installed),
            &[conflicting_link, independent_link.clone()],
            &[],
            None,
        );
        let tools = installed_first
            .iter()
            .flat_map(|(_, _, instance)| {
                instance
                    .manifest()
                    .tools
                    .iter()
                    .map(|tool| tool.name.as_str())
            })
            .collect::<Vec<_>>();
        assert!(tools.contains(&"installed_outline"));
        assert!(tools.contains(&"linked_tool"));
        assert!(!tools.contains(&"linked_outline"));

        let workspace = fixture.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let cli = fixture.path().join("cli-override");
        let env = fixture.path().join("env-override");
        write_manifest(&cli, "cli", &installed_manifest("cli", "cli_tool"));
        write_manifest(&env, "env", &installed_manifest("env", "env_tool"));

        for (cli_arg, env_var, dirs, expected) in [
            (
                Some(cli.to_str().unwrap()),
                Some(env.to_str().unwrap()),
                resolve_extension_dirs(
                    Some(cli.to_str().unwrap()),
                    Some(env.to_str().unwrap()),
                    Some(installed.clone()),
                    &workspace,
                ),
                "cli",
            ),
            (
                None,
                Some(env.to_str().unwrap()),
                resolve_extension_dirs(
                    None,
                    Some(env.to_str().unwrap()),
                    Some(installed),
                    &workspace,
                ),
                "env",
            ),
        ] {
            let selected_links =
                crate::adapters::daemon::engine::linked_roots_for_extension_discovery(
                    cli_arg,
                    env_var,
                    std::slice::from_ref(&independent_link),
                );
            assert!(
                selected_links.is_empty(),
                "explicit override must suppress configured links"
            );
            let registered = load_linked_for_test(&dirs, selected_links, &[], None);
            assert_eq!(
                registered
                    .iter()
                    .map(|(name, _, _)| name.as_str())
                    .collect::<Vec<_>>(),
                vec![expected],
                "explicit directory overrides must replace defaults and linked roots"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn linked_packages_obey_disabled_names_and_cancellation_before_registration() {
        if let Some(base) = std::env::var_os(LINKED_CANCELLATION_CAPTURE_ROOT) {
            let base = PathBuf::from(base);
            let disabled = load_linked_for_test(
                &[],
                &[base.join("reserved-first"), base.join("reserved-second")],
                &["reserved".to_owned()],
                None,
            );
            assert!(disabled.is_empty());

            let cancelled = std::sync::atomic::AtomicBool::new(true);
            let registered = load_linked_for_test(
                &[],
                &[base.join("PRIVATE_CANCELLED_LOADER_SENTINEL")],
                &[],
                Some(&cancelled),
            );
            assert!(registered.is_empty());

            let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let cancellation_signal = std::sync::Arc::clone(&cancelled);
            let initialization_started = base.join("initialization-started");
            let initialization_release = base.join("initialization-release");
            let cancellation_thread = std::thread::spawn(move || {
                while !initialization_started.exists() {
                    std::thread::yield_now();
                }
                cancellation_signal.store(true, std::sync::atomic::Ordering::Release);
                std::fs::write(initialization_release, []).unwrap();
            });
            let registered = load_linked_for_test(
                &[],
                &[base.join("cancel-during-initialize")],
                &[],
                Some(cancelled.as_ref()),
            );
            cancellation_thread.join().unwrap();
            assert!(
                registered.is_empty(),
                "an eager linked extension must not register after cancellation during initialize"
            );
            assert!(
                base.join("cancelled-instance-shutdown").exists(),
                "the initialized sidecar must be shut down when cancellation wins"
            );
            return;
        }

        let fixture = TempDir::new().unwrap();
        for directory in ["reserved-first", "reserved-second"] {
            write_linked_package(
                &fixture.path().join(directory),
                "reserved",
                directory,
                "lazy",
                "#!/bin/sh\nexit 0\n",
            );
        }
        let cancellation_script = format!(
            r#"#!/bin/sh
touch '{}'
while ! test -f '{}'; do sleep 0.01; done
read -r initialize
printf '%s\n' '{{"jsonrpc":"2.0","id":0,"result":{{"type":"Initialized","data":{{"tools":[{{"name":"cancel_probe","description":"probe","schema_json":"{{}}"}}],"events":[],"capabilities":[]}}}}}}'
read -r shutdown
touch '{}'
"#,
            fixture.path().join("initialization-started").display(),
            fixture.path().join("initialization-release").display(),
            fixture.path().join("cancelled-instance-shutdown").display(),
        );
        write_linked_package(
            &fixture.path().join("cancel-during-initialize"),
            "cancel_during_initialize",
            "cancel_probe",
            "eager",
            &cancellation_script,
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(
                "adapters::extension::discovery::tests::linked_packages_obey_disabled_names_and_cancellation_before_registration",
            )
            .arg("--exact")
            .arg("--nocapture")
            .env(LINKED_CANCELLATION_CAPTURE_ROOT, fixture.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "disabled/cancellation child failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(
            stderr,
            "tower: info — extension 'reserved' disabled by [extensions] disabled\n\
             tower: warning — skipping linked extension entry 1 [identity-conflict]\n"
        );
        assert!(!stderr.contains("PRIVATE_CANCELLED_LOADER_SENTINEL"));
    }

    #[cfg(unix)]
    #[test]
    fn linked_packages_use_existing_eager_and_lazy_supervision_paths() {
        let fixture = TempDir::new().unwrap();
        let eager_trace = fixture.path().join("eager-trace");
        let lazy_trace = fixture.path().join("lazy-trace");
        let restart_count = fixture.path().join("restart-count");

        let eager_script = format!(
            r#"#!/bin/sh
printf '%s\n' spawned >> '{}'
read -r initialize
printf '%s\n' initialized >> '{}'
printf '%s\n' '{{"jsonrpc":"2.0","id":0,"result":{{"type":"Initialized","data":{{"tools":[{{"name":"eager_probe","description":"probe","schema_json":"{{}}"}}],"events":[],"capabilities":[]}}}}}}'
while read -r request; do
  case "$request" in
    *'"method":"invokeTool"'*) printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"type":"ToolResult","data":{{"kind":"eager"}}}}}}' ;;
    *'"method":"shutdown"'*) printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"type":"ShutdownAck"}}}}'; exit 0 ;;
  esac
done
"#,
            eager_trace.display(),
            eager_trace.display()
        );
        let lazy_script = format!(
            r#"#!/bin/sh
printf '%s\n' spawned >> '{}'
read -r initialize
printf '%s\n' initialized >> '{}'
printf '%s\n' '{{"jsonrpc":"2.0","id":0,"result":{{"type":"Initialized","data":{{"tools":[{{"name":"lazy_probe","description":"probe","schema_json":"{{}}"}}],"events":[],"capabilities":[]}}}}}}'
while read -r request; do
  case "$request" in
    *'"method":"invokeTool"'*) printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"type":"ToolResult","data":{{"kind":"lazy"}}}}}}' ;;
    *'"method":"shutdown"'*) printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"type":"ShutdownAck"}}}}'; exit 0 ;;
  esac
done
"#,
            lazy_trace.display(),
            lazy_trace.display()
        );
        let restart_script = format!(
            r#"#!/bin/sh
count=0
if test -f '{}'; then count=$(cat '{}'); fi
count=$((count + 1))
printf '%s' "$count" > '{}'
read -r initialize
printf '%s\n' '{{"jsonrpc":"2.0","id":0,"result":{{"type":"Initialized","data":{{"tools":[{{"name":"restart_probe","description":"probe","schema_json":"{{}}"}}],"events":[],"capabilities":[]}}}}}}'
while read -r request; do
  case "$request" in
    *'"method":"invokeTool"'*)
      if test "$count" -eq 1; then exit 1; fi
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"type":"ToolResult","data":{{"generation":2}}}}}}'
      ;;
    *'"method":"shutdown"'*) printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"type":"ShutdownAck"}}}}'; exit 0 ;;
  esac
done
"#,
            restart_count.display(),
            restart_count.display(),
            restart_count.display()
        );

        let eager = fixture.path().join("eager");
        let lazy = fixture.path().join("lazy");
        let restart = fixture.path().join("restart");
        write_linked_package(&eager, "eager", "eager_probe", "eager", &eager_script);
        write_linked_package(&lazy, "lazy", "lazy_probe", "lazy", &lazy_script);
        write_linked_package(
            &restart,
            "restart",
            "restart_probe",
            "lazy",
            &restart_script,
        );

        let mut registry = crate::domain::extension_host::ExtensionRegistry::new();
        super::load_extensions_with_register_cancellable(
            &[],
            &[eager, lazy, restart],
            make_host_deps(),
            Duration::from_secs(2),
            &[],
            &ExtensionInitConfigMap::new(),
            None,
            |instance, _, _| registry.register(instance).unwrap(),
        );

        assert_eq!(
            std::fs::read_to_string(&eager_trace).unwrap(),
            "spawned\ninitialized\n"
        );
        assert!(
            !lazy_trace.exists(),
            "lazy package spawned during discovery"
        );
        assert!(
            !restart_count.exists(),
            "lazy supervisor spawned during discovery"
        );
        let declared = registry
            .declared_tools()
            .into_iter()
            .map(|(_, tool)| tool.name)
            .collect::<Vec<_>>();
        assert_eq!(declared, vec!["eager_probe", "lazy_probe", "restart_probe"]);
        assert_eq!(
            registry
                .invoke(
                    "eager_probe",
                    serde_json::json!({}),
                    &crate::domain::NeverCancelled,
                )
                .unwrap(),
            serde_json::json!({"kind": "eager"})
        );
        assert_eq!(
            registry
                .invoke(
                    "lazy_probe",
                    serde_json::json!({}),
                    &crate::domain::NeverCancelled,
                )
                .unwrap(),
            serde_json::json!({"kind": "lazy"})
        );
        assert_eq!(
            std::fs::read_to_string(&lazy_trace).unwrap(),
            "spawned\ninitialized\n"
        );

        assert!(
            registry
                .invoke(
                    "restart_probe",
                    serde_json::json!({}),
                    &crate::domain::NeverCancelled,
                )
                .is_err()
        );
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(
            registry
                .invoke(
                    "restart_probe",
                    serde_json::json!({}),
                    &crate::domain::NeverCancelled,
                )
                .unwrap(),
            serde_json::json!({"generation": 2})
        );
        assert_eq!(std::fs::read_to_string(restart_count).unwrap(), "2");
    }

    // ── resolve_command_paths helper ──────────────────────────────────────────

    #[test]
    fn relative_command_with_dir_component_is_resolved() {
        use super::resolve_command_paths;
        let manifest = ExtensionManifest {
            name: "test".to_owned(),
            version: "0.1.0".to_owned(),
            command: vec!["./test-bin".to_owned()],
            activation: Activation::Lazy,
            tools: vec![],
            events: EventsSection::default(),
            capabilities: CapabilitiesSection::default(),
            reload: extension_protocol::ReloadPolicy::Unsupported,
        };
        let ext_dir = Path::new("/ws/.tower/extensions/test");
        let resolved = resolve_command_paths(manifest, ext_dir);
        assert_eq!(
            resolved.command[0], "/ws/.tower/extensions/test/test-bin",
            "relative command must be resolved against ext_dir"
        );
    }

    #[test]
    fn absolute_command_is_unchanged() {
        use super::resolve_command_paths;
        let manifest = ExtensionManifest {
            name: "test".to_owned(),
            version: "0.1.0".to_owned(),
            command: vec!["/usr/bin/my-ext".to_owned()],
            activation: Activation::Lazy,
            tools: vec![],
            events: EventsSection::default(),
            capabilities: CapabilitiesSection::default(),
            reload: extension_protocol::ReloadPolicy::Unsupported,
        };
        let ext_dir = Path::new("/ws/.tower/extensions/test");
        let resolved = resolve_command_paths(manifest, ext_dir);
        assert_eq!(resolved.command[0], "/usr/bin/my-ext");
    }

    /// A bare binary name (no separator) is the extension's own sidecar binary
    /// shipped alongside its manifest, so it MUST resolve relative to the
    /// extension directory — not be left as a $PATH lookup. Regression: shipped
    /// `extension.toml` files use bare names (e.g. `ast_extension`) and failed to
    /// spawn ("No such file or directory") when bare names were not resolved.
    #[test]
    fn bare_executable_name_is_resolved_to_ext_dir() {
        use super::resolve_command_paths;
        let manifest = ExtensionManifest {
            name: "test".to_owned(),
            version: "0.1.0".to_owned(),
            command: vec!["ast_extension".to_owned()],
            activation: Activation::Eager,
            tools: vec![],
            events: EventsSection::default(),
            capabilities: CapabilitiesSection::default(),
            reload: extension_protocol::ReloadPolicy::Unsupported,
        };
        let ext_dir = Path::new("/ws/.tower/extensions/ast");
        let resolved = resolve_command_paths(manifest, ext_dir);
        assert_eq!(
            resolved.command[0], "/ws/.tower/extensions/ast/ast_extension",
            "a bare sidecar binary name must resolve relative to the extension dir"
        );
    }

    /// Guard against the class of bug where a shipped `extension.toml` is not
    /// itself discovery-valid (the e2e suites build manifests in code and bypass
    /// the real files). Asserts each reference manifest parses and — per spec 25
    /// AC3 — declares `eager` activation whenever it subscribes to events.
    #[test]
    fn shipped_reference_manifests_are_discovery_valid() {
        let ws = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let exts_dir = ws.join("extensions");
        for name in ["ast", "fmt", "hello", "lsp"] {
            let path = exts_dir.join(name).join("extension.toml");
            let contents = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            let manifest: ExtensionManifest = toml::from_str(&contents)
                .unwrap_or_else(|e| panic!("parse {}: {e}", path.display()));
            assert!(!manifest.command.is_empty(), "{name}: empty command");
            if !manifest.events.subscribe.is_empty() {
                assert!(
                    matches!(manifest.activation, Activation::Eager),
                    "{name}: subscribes to events {:?} but activation is {:?} — \
                     event subscribers must be eager (spec 25 AC3)",
                    manifest.events.subscribe,
                    manifest.activation
                );
            }
        }
    }
}
