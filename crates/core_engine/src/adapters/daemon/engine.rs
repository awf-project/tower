//! Engine assembly: open Sled, scan, build shared state, load extensions,
//! start the watcher. Extracted from the old `main.rs::run` so both the daemon
//! and (Phase A) the stdio path share one setup. Serving is the caller's job.
#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::env;
use std::io::Write as _;
use std::num::NonZeroUsize;
use std::path::Path;
#[cfg(feature = "testing")]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use extension_protocol::ExtensionFault;
use sha2::{Digest, Sha256};

use super::catch_up::{CatchUpError, CatchUpFailure, ExtensionCatchUpCoordinator};
use crate::adapters::SledStorageAdapter;
use crate::adapters::agent_memory_storage::{InMemoryAgentMemoryStorage, SledAgentMemoryStorage};
use crate::adapters::ast_index::{
    XdgAstIndexAdapter, compute_workspace_key, global_ast_workspace_dir, workspace_ast_dir,
};
use crate::adapters::cli::{GlobalOpts, resolve_extensions_dir_arg, resolve_workspace_root};
use crate::adapters::config::lsp::{
    lsp_initialize_payload_with_diagnostics_timeout, validate_lsp_commands,
};
use crate::adapters::config::{
    AgentMemoryConfig, AgentMemoryConfigurationReason, AgentMemoryInitConfig,
    AgentMemoryPersistenceMode, AgentMemoryStartupPolicy, ConfigError, QueryableProjects,
    ShellConfig, TowerConfig,
};
use crate::adapters::daemon::instrumentation::StartupInstrumentation;
use crate::adapters::daemon::lifecycle::{
    CapabilityDependency, CapabilityReadiness, DaemonLifecycle, ReadinessController,
    ReadinessWaitError, StartupFailureClass, StartupPhase,
};
use crate::adapters::daemon::socket::WorkspaceDaemonOwner;
use crate::adapters::daemon::wire::StartupInstrumentationSnapshot;
use crate::adapters::daemon::{CommittedEventPublisher, ExtensionDependencyPolicy, SnapshotEntry};
use crate::adapters::extension::discovery::ExtensionRequestTimeouts;
use crate::adapters::extension::host_deps::ApplyEditsHostPort;
use crate::adapters::extension::supervisor::SidecarReloadCandidateAdapter;
use crate::adapters::extension::{
    ExtensionInitConfigMap, ExtensionSupervisor, HostDeps as ExtensionHostDeps,
    global_extensions_dir, resolve_extension_dirs,
};
use crate::adapters::fs::RealFs;
use crate::adapters::fs::dependency_source::FsDependencySource;
#[cfg(any(test, feature = "startup-test-hooks"))]
use crate::adapters::fs::scan::ReconciliationMetrics;
#[cfg(feature = "startup-test-hooks")]
use crate::adapters::fs::scan::collect_reconciliation_metrics;
use crate::adapters::fs::scan::{ReconciliationReport, ScanError};
use crate::adapters::mcp::PushEvent;
use crate::adapters::mcp::diagnostics::{DiagnosticsReader, NoOpDiagnosticsReader};
use crate::adapters::mcp::native_tools::EngineState;
use crate::adapters::watcher::{NotifyWatcherAdapter, RenameCoordinator, WatcherError};
#[cfg(feature = "startup-test-hooks")]
use crate::application::extension_reload::ReloadTransitionObserver;
use crate::application::extension_reload::{
    ExtensionContract, PreparedReloadCandidate, ReloadActivation, ReloadCandidatePort, ReloadClock,
    ReloadCoordinator, ReloadEventPort, ReloadFenceToken, ReloadReason, ReloadRegistration,
    ReloadTarget, ReloadTargetPort, ReloadTargetState,
};
use crate::domain::extension_host::{
    ExtensionBuildId, ExtensionGeneration, ExtensionId, ExtensionProcessGeneration,
    ExtensionRegistry, InvokeError, RegistrationError, WeakExtensionSlot,
};
use crate::domain::index::InvertedIndex;
use crate::domain::mutation::FileMutationService;
use crate::domain::search::DependencyIndexSnapshot;
use crate::domain::workspace::ProjectWorkspace;
use crate::domain::{CancellationSignal, DomainError};
#[cfg(feature = "startup-test-hooks")]
use crate::ports::PortError;
use crate::ports::inbound::{
    FileMutationUseCase, WorkspaceApplyEditsRequest, WorkspaceApplyEditsResult,
};
use crate::ports::{
    AgentMemoryGetRequest, AgentMemoryGetResult, AgentMemoryNamespace, AgentMemoryScanRequest,
    AgentMemoryScanResult, AgentMemoryStorageBounds, AgentMemoryStorageError,
    AgentMemoryStoragePort, AgentMemoryTransactionOutcome, AgentMemoryTransactionRequest,
    AstIndexPort, ExtensionHostPort, NoOpDocumentSync,
};
use extension_protocol::ExtensionManifest;

type SharedFormatQueue = Arc<dyn crate::adapters::formatter::FormatQueuePort + Send + Sync>;
type FormatterEchoSet = Arc<Mutex<HashMap<String, ()>>>;
const BUNDLED_DEBUG_MANIFEST: &str = include_str!("../../../../../extensions/debug/extension.toml");

/// Name prefix of the directories a new agent-memory store is staged in.
const AGENT_MEMORY_STAGING_PREFIX: &str = "agent_memory.staging-";
/// File proving that Tower created a staging directory.
const AGENT_MEMORY_STAGING_MARKER: &str = ".tower-agent-memory-staging";
const AGENT_MEMORY_STAGING_CONTENTS: &[u8] = b"tower agent-memory staging v1\n";
const AGENT_MEMORY_SCHEMA: &str = "schema";
const AGENT_MEMORY_SCHEMA_CONTENTS: &[u8] = b"1";

/// Publish a new store root only once it durably carries its schema marker.
///
/// Writing the marker after Sled created the store left a window where a
/// daemon killed mid-creation produced an unmarked root that every later
/// start rejected as incompatible. The root is instead built in a uniquely
/// named, exclusively created staging directory, flushed, and renamed into
/// place before Sled opens it.
fn create_marked_store_root(root: &Path) -> std::io::Result<()> {
    let parent = root
        .parent()
        .ok_or_else(|| std::io::Error::other("agent-memory root has no parent"))?;
    std::fs::create_dir_all(parent)?;
    clear_interrupted_store_staging(parent);
    let staged = create_unique_staging_directory(parent)?;
    let published = (|| {
        write_durably(
            &staged.join(AGENT_MEMORY_STAGING_MARKER),
            AGENT_MEMORY_STAGING_CONTENTS,
        )?;
        write_durably(
            &staged.join(AGENT_MEMORY_SCHEMA),
            AGENT_MEMORY_SCHEMA_CONTENTS,
        )?;
        std::fs::File::open(&staged)?.sync_all()?;
        std::fs::rename(&staged, root)?;
        std::fs::File::open(parent)?.sync_all()
    })();
    if published.is_err() {
        remove_owned_staging(&staged);
        return published;
    }
    // The ownership marker has no meaning inside the live store. Leaving it
    // behind after a failure here is harmless, so this is best effort.
    if std::fs::remove_file(root.join(AGENT_MEMORY_STAGING_MARKER)).is_ok()
        && let Ok(directory) = std::fs::File::open(root)
    {
        let _ = directory.sync_all();
    }
    Ok(())
}

fn create_unique_staging_directory(parent: &Path) -> std::io::Result<std::path::PathBuf> {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    for _ in 0..16 {
        let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let staged = parent.join(format!(
            "{AGENT_MEMORY_STAGING_PREFIX}{}-{nanos}-{sequence}",
            std::process::id()
        ));
        // `create_dir` fails if anything already exists at that path, so a
        // staging directory is never one Tower did not create.
        match std::fs::create_dir(&staged) {
            Ok(()) => return Ok(staged),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::other(
        "no unused agent-memory staging directory name",
    ))
}

fn write_durably(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

/// Remove staging directories left by a daemon killed before its rename.
///
/// Only directories Tower can prove it created are touched: they carry the
/// staging name and Tower's exact ownership marker, and hold nothing else but
/// Tower's exact schema marker. Files are removed one by one and the
/// directory with a non-recursive removal, so anything else survives. An
/// empty directory left by a kill before its marker was written is kept.
fn clear_interrupted_store_staging(parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(AGENT_MEMORY_STAGING_PREFIX))
        {
            remove_owned_staging(&entry.path());
        }
    }
}

fn remove_owned_staging(staged: &Path) {
    if !is_owned_staging(staged) {
        return;
    }
    for name in [AGENT_MEMORY_SCHEMA, AGENT_MEMORY_STAGING_MARKER] {
        match std::fs::remove_file(staged.join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return,
        }
    }
    let _ = std::fs::remove_dir(staged);
}

fn is_owned_staging(staged: &Path) -> bool {
    // Each file must hold exactly what Tower writes there, and the ownership
    // marker must be present: without it, nothing proves Tower made the
    // directory, so an empty or partial one is left in place.
    let holds = |name: &str, expected: &[u8]| {
        let path = staged.join(name);
        // Ownership is not established yet, so a file of the wrong size is
        // rejected from its metadata and the read is bounded: a huge or sparse
        // file under this name must never be loaded into memory.
        let expected_len = expected.len() as u64;
        if !std::fs::symlink_metadata(&path)
            .is_ok_and(|metadata| metadata.file_type().is_file() && metadata.len() == expected_len)
        {
            return false;
        }
        let Ok(file) = std::fs::File::open(&path) else {
            return false;
        };
        let mut contents = Vec::with_capacity(expected.len() + 1);
        std::io::Read::read_to_end(
            &mut std::io::Read::take(file, expected_len + 1),
            &mut contents,
        )
        .is_ok_and(|_| contents == expected)
    };
    if !std::fs::symlink_metadata(staged).is_ok_and(|metadata| metadata.file_type().is_dir()) {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(staged) else {
        return false;
    };
    let mut marked = false;
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let name = entry.file_name();
        let expected = if name == AGENT_MEMORY_STAGING_MARKER {
            marked = true;
            AGENT_MEMORY_STAGING_CONTENTS
        } else if name == AGENT_MEMORY_SCHEMA {
            AGENT_MEMORY_SCHEMA_CONTENTS
        } else {
            return false;
        };
        if !name.to_str().is_some_and(|name| holds(name, expected)) {
            return false;
        }
    }
    marked
}

pub fn host_memory_configuration(
    workspace_root: &Path,
    config: &AgentMemoryConfig,
) -> Result<(Arc<dyn AgentMemoryStoragePort>, AgentMemoryInitConfig), ConfigError> {
    let incompatible_startup = || ConfigError::InvalidAgentMemoryConfiguration {
        field: "agent_memory.storage.startup_policy",
        reason: AgentMemoryConfigurationReason::IncompatibleStartupPolicy,
    };
    let bounds = AgentMemoryStorageBounds::try_new(
        config.limits.max_query_bytes as usize,
        config.limits.max_body_bytes as usize,
        config.limits.max_results,
        config.limits.max_batch_items as usize,
        config.limits.max_batch_items as usize,
        config.limits.max_response_bytes as usize,
        64,
    )
    .map_err(|_| incompatible_startup())?;
    let project_key = compute_workspace_key(workspace_root);
    let root = workspace_root.join(".tower/agent_memory");
    let schema = root.join("schema");
    let existing_schema = std::fs::read(&schema).ok();
    let compatible = existing_schema.as_deref() == Some(b"1");
    let new_store = !root.exists();

    let durable = || -> Result<Arc<dyn AgentMemoryStoragePort>, ConfigError> {
        if root.exists() && !compatible {
            return Err(incompatible_startup());
        }
        if new_store {
            create_marked_store_root(&root).map_err(|_| incompatible_startup())?;
        }
        let storage =
            SledAgentMemoryStorage::open(&root, bounds).map_err(|_| incompatible_startup())?;
        Ok(Arc::new(storage))
    };

    let (storage, persistence_mode, durable_data_unavailable) = match config.storage.startup_policy
    {
        AgentMemoryStartupPolicy::Fail => (durable()?, AgentMemoryPersistenceMode::Durable, false),
        AgentMemoryStartupPolicy::ReadOnly => {
            if !compatible {
                return Err(incompatible_startup());
            }
            (
                Arc::new(ReadOnlyAgentMemoryStorage(durable()?)) as Arc<dyn AgentMemoryStoragePort>,
                AgentMemoryPersistenceMode::ReadOnly,
                false,
            )
        }
        AgentMemoryStartupPolicy::InMemory => match durable() {
            Ok(storage) => (storage, AgentMemoryPersistenceMode::Durable, false),
            Err(_) => (
                Arc::new(InMemoryAgentMemoryStorage::new(bounds))
                    as Arc<dyn AgentMemoryStoragePort>,
                AgentMemoryPersistenceMode::InMemory,
                true,
            ),
        },
    };
    #[cfg(debug_assertions)]
    let storage = crate::adapters::agent_memory_storage::ProcessStorageSpy::wrap(storage);
    Ok((
        storage,
        AgentMemoryInitConfig {
            project_key,
            persistence_mode,
            durable_data_unavailable,
            limits: config.limits.clone(),
            privacy: config.privacy.clone(),
            provider: config.provider.clone(),
        },
    ))
}

pub(crate) fn install_agent_memory_init(
    config: &mut TowerConfig,
    init: &AgentMemoryInitConfig,
) -> Result<(), String> {
    let payload = serde_json::to_value(init)
        .map_err(|_| "agent memory initialization configuration is invalid".to_owned())?
        .as_object()
        .cloned()
        .ok_or_else(|| "agent memory initialization configuration is invalid".to_owned())?;
    config
        .extensions
        .initialize
        .insert("agent_memory".to_owned(), payload);
    Ok(())
}

/// Host-owned resources selected once during agent-memory startup.
///
/// Storage errors are returned to the caller without changing the selected
/// persistence mode. Provider work receives one absolute deadline for all
/// attempts, so retries cannot refresh the configured budget.
pub struct AgentMemoryRuntime {
    storage: Arc<dyn AgentMemoryStoragePort>,
    init: AgentMemoryInitConfig,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentMemoryProviderStep<T, E> {
    Complete(Result<T, E>),
    Retry,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentMemoryProviderOutcome<T, E> {
    NotConfigured,
    Complete(Result<T, E>),
    TimedOut,
}

impl AgentMemoryRuntime {
    pub(crate) fn new(
        storage: Arc<dyn AgentMemoryStoragePort>,
        init: AgentMemoryInitConfig,
    ) -> Self {
        Self { storage, init }
    }

    pub fn initialization(&self) -> &AgentMemoryInitConfig {
        &self.init
    }

    fn storage(&self) -> Arc<dyn AgentMemoryStoragePort> {
        Arc::clone(&self.storage)
    }

    pub fn get(
        &self,
        namespace: &AgentMemoryNamespace,
        request: AgentMemoryGetRequest,
    ) -> Result<AgentMemoryGetResult, AgentMemoryStorageError> {
        self.storage.get(namespace, request)
    }

    pub fn run_provider_operation<T, E>(
        &self,
        mut operation: impl FnMut(Instant) -> AgentMemoryProviderStep<T, E>,
    ) -> AgentMemoryProviderOutcome<T, E> {
        self.run_provider_operation_with_clock(Instant::now, &mut operation)
    }

    pub(crate) fn run_provider_operation_with_clock<T, E>(
        &self,
        mut now: impl FnMut() -> Instant,
        operation: &mut impl FnMut(Instant) -> AgentMemoryProviderStep<T, E>,
    ) -> AgentMemoryProviderOutcome<T, E> {
        let Some(provider) = &self.init.provider else {
            return AgentMemoryProviderOutcome::NotConfigured;
        };
        let deadline = now() + Duration::from_millis(provider.timeout_ms);
        loop {
            if now() >= deadline {
                return AgentMemoryProviderOutcome::TimedOut;
            }
            match operation(deadline) {
                AgentMemoryProviderStep::Complete(result) => {
                    return AgentMemoryProviderOutcome::Complete(result);
                }
                AgentMemoryProviderStep::Retry => {}
            }
        }
    }
}

struct ReadOnlyAgentMemoryStorage(Arc<dyn AgentMemoryStoragePort>);

impl AgentMemoryStoragePort for ReadOnlyAgentMemoryStorage {
    fn get(
        &self,
        namespace: &AgentMemoryNamespace,
        request: AgentMemoryGetRequest,
    ) -> Result<AgentMemoryGetResult, AgentMemoryStorageError> {
        self.0.get(namespace, request)
    }

    fn scan(
        &self,
        namespace: &AgentMemoryNamespace,
        request: AgentMemoryScanRequest,
    ) -> Result<AgentMemoryScanResult, AgentMemoryStorageError> {
        self.0.scan(namespace, request)
    }

    fn transact(
        &self,
        _namespace: &AgentMemoryNamespace,
        _request: AgentMemoryTransactionRequest,
    ) -> Result<AgentMemoryTransactionOutcome, AgentMemoryStorageError> {
        Err(AgentMemoryStorageError::Unavailable)
    }
}
#[derive(Debug)]
pub enum PreparationError {
    Cancelled,
    Storage,
    Reconciliation,
    WatcherRegistration,
    WatcherCatchUp,
    WatcherBarrier,
    ExtensionDiscovery,
    DependencyIndex,
}

impl std::fmt::Display for PreparationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Cancelled => "workspace preparation was cancelled",
            Self::Storage => "workspace storage preparation failed",
            Self::Reconciliation => "workspace reconciliation failed",
            Self::WatcherRegistration => "workspace watcher registration failed",
            Self::WatcherCatchUp => "workspace watcher catch-up failed",
            Self::WatcherBarrier => "workspace watcher barrier failed",
            Self::ExtensionDiscovery => "workspace extension discovery failed",
            Self::DependencyIndex => "dependency index preparation failed",
        })
    }
}

impl std::error::Error for PreparationError {}

pub struct DependencySnapshotState {
    snapshot: RwLock<Arc<DependencyIndexSnapshot>>,
}

impl DependencySnapshotState {
    pub fn new(snapshot: Arc<DependencyIndexSnapshot>) -> Self {
        Self {
            snapshot: RwLock::new(snapshot),
        }
    }

    pub fn load(&self) -> Arc<DependencyIndexSnapshot> {
        Arc::clone(
            &self
                .snapshot
                .read()
                .unwrap_or_else(|poison| poison.into_inner()),
        )
    }

    pub fn publish(&self, snapshot: Arc<DependencyIndexSnapshot>) -> Arc<DependencyIndexSnapshot> {
        std::mem::replace(
            &mut *self
                .snapshot
                .write()
                .unwrap_or_else(|poison| poison.into_inner()),
            snapshot,
        )
    }

    #[cfg(test)]
    pub(crate) fn poison_for_test(self: &Arc<Self>) {
        let state = Arc::clone(self);
        let _ = std::thread::spawn(move || {
            let _guard = state
                .snapshot
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            panic!("poison dependency snapshot state");
        })
        .join();
    }
}

pub struct PreparedEngine {
    handle: Mutex<Option<EngineHandle>>,
    reload_runtime: ReloadRuntime,
}

pub(crate) struct ReloadRuntime {
    coordinator: Arc<ReloadCoordinator>,
    state: Arc<ReloadRuntimeState>,
}

struct ReloadRuntimeState {
    cancellation: Arc<AtomicBool>,
    cleanup_handles: Arc<Mutex<ReloadCleanupHandles>>,
    cleanup_changed: Arc<Condvar>,
}

#[derive(Default)]
struct ReloadCleanupHandles {
    stopping: bool,
    next_request_id: u64,
    active: HashSet<u64>,
    terminal: Option<ReloadRuntimeTerminal>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReloadRuntimeTerminal {
    DaemonStopping,
}

struct ReloadCleanupGuard {
    request_id: u64,
    cancellation: Arc<AtomicBool>,
    cleanup_handles: Arc<Mutex<ReloadCleanupHandles>>,
    cleanup_changed: Arc<Condvar>,
}

impl CancellationSignal for ReloadCleanupGuard {
    fn is_cancelled(&self) -> bool {
        self.cancellation.load(Ordering::Acquire)
    }
}

impl Drop for ReloadCleanupGuard {
    fn drop(&mut self) {
        let mut handles = self
            .cleanup_handles
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        handles.active.remove(&self.request_id);
        self.cleanup_changed.notify_all();
    }
}

impl ReloadRuntimeState {
    fn new() -> Self {
        Self {
            cancellation: Arc::new(AtomicBool::new(false)),
            cleanup_handles: Arc::new(Mutex::new(ReloadCleanupHandles::default())),
            cleanup_changed: Arc::new(Condvar::new()),
        }
    }
}

impl ReloadRegistration for ReloadRuntimeState {
    fn register(&self) -> Option<Box<dyn CancellationSignal>> {
        let mut handles = self
            .cleanup_handles
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if handles.stopping {
            return None;
        }

        let request_id = loop {
            let request_id = handles.next_request_id;
            handles.next_request_id = handles.next_request_id.wrapping_add(1);
            if handles.active.insert(request_id) {
                break request_id;
            }
        };
        Some(Box::new(ReloadCleanupGuard {
            request_id,
            cancellation: Arc::clone(&self.cancellation),
            cleanup_handles: Arc::clone(&self.cleanup_handles),
            cleanup_changed: Arc::clone(&self.cleanup_changed),
        }))
    }
}

impl ReloadRuntime {
    fn new(coordinator: Arc<ReloadCoordinator>, state: Arc<ReloadRuntimeState>) -> Self {
        Self { coordinator, state }
    }

    pub(crate) fn cancel_and_join(&self) {
        let mut handles = self
            .state
            .cleanup_handles
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !handles.stopping {
            handles.stopping = true;
            handles
                .terminal
                .get_or_insert(ReloadRuntimeTerminal::DaemonStopping);
            self.state.cancellation.store(true, Ordering::Release);
        }
        let _handles = self
            .state
            .cleanup_changed
            .wait_while(handles, |handles| !handles.active.is_empty())
            .unwrap_or_else(|poison| poison.into_inner());
    }
}

struct DaemonReloadTargets {
    registry: Arc<RwLock<ExtensionRegistry>>,
}

impl ReloadTargetPort for DaemonReloadTargets {
    fn inspect(&self, extension_id: &ExtensionId) -> ReloadTargetState {
        let slot = self
            .registry
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .extension_slot(extension_id);
        let Some(slot) = slot else {
            return ReloadTargetState::Unknown;
        };
        let generation = slot.current_generation();
        let Some((manifest, initialized)) = generation.contract_source() else {
            return ReloadTargetState::NotRunning;
        };
        let Ok(contract) = ExtensionContract::from_initialized(&manifest, &initialized) else {
            return ReloadTargetState::NotRunning;
        };
        #[cfg(feature = "startup-test-hooks")]
        let state_owned = std::env::var_os("TOWER_TEST_HELPER_CONTROL_DIR")
            .and_then(|root| {
                std::fs::read_to_string(std::path::PathBuf::from(root).join("state_owned")).ok()
            })
            .is_some_and(|contents| {
                contents
                    .lines()
                    .any(|candidate| candidate.trim() == extension_id.as_str())
            });
        #[cfg(not(feature = "startup-test-hooks"))]
        let state_owned = false;
        ReloadTargetState::Running(ReloadTarget {
            slot,
            contract,
            build_id: generation.build_id().clone(),
            generation: generation.generation(),
            state_owned,
        })
    }
}

#[derive(Default)]
struct DaemonReloadCandidates {
    adapter: RwLock<Option<Arc<dyn ReloadCandidatePort>>>,
}

impl DaemonReloadCandidates {
    fn install(&self, adapter: Arc<dyn ReloadCandidatePort>) {
        *self
            .adapter
            .write()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(adapter);
    }

    fn adapter(&self) -> Option<Arc<dyn ReloadCandidatePort>> {
        self.adapter
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }
}

impl ReloadCandidatePort for DaemonReloadCandidates {
    fn prepare(
        &self,
        extension_id: &ExtensionId,
        generation: ExtensionProcessGeneration,
        initialize_deadline: Instant,
        cancellation: &dyn crate::domain::CancellationSignal,
    ) -> Result<Box<dyn PreparedReloadCandidate>, ReloadReason> {
        self.adapter().ok_or(ReloadReason::NotRunning)?.prepare(
            extension_id,
            generation,
            initialize_deadline,
            cancellation,
        )
    }

    fn retire(
        &self,
        generation: ExtensionGeneration,
        cleanup_deadline: Instant,
    ) -> Result<(), ReloadReason> {
        self.adapter()
            .ok_or(ReloadReason::CleanupFailed)?
            .retire(generation, cleanup_deadline)
    }
}

struct ReloadDeliveryState {
    extension_id: ExtensionId,
    candidate_generation: ExtensionProcessGeneration,
    delivery: Arc<super::delivery::ExtensionDelivery>,
}

struct DaemonReloadEvents {
    state: Arc<RwLock<EngineState>>,
    publisher: Arc<CommittedEventPublisher>,
    next_fence: AtomicU64,
    fences: Mutex<HashMap<u64, ReloadDeliveryState>>,
    #[cfg(feature = "startup-test-hooks")]
    recorder: HostReloadDeliveryRecorder,
}

#[cfg(feature = "startup-test-hooks")]
#[derive(Clone, Copy)]
struct HostReloadDeliveryRecorder;

#[cfg(feature = "startup-test-hooks")]
impl HostReloadDeliveryRecorder {
    fn record(
        &self,
        extension_id: &ExtensionId,
        generation: ExtensionProcessGeneration,
        milestone: &str,
        status: &str,
        sequence: u64,
    ) {
        let Some(control_dir) = std::env::var_os("TOWER_TEST_HELPER_CONTROL_DIR") else {
            return;
        };
        static RECORD_LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
        let _guard = RECORD_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let record = serde_json::json!({
            "milestone": milestone,
            "extension_id": extension_id.as_str(),
            "generation": generation.get(),
            "status": status,
            "sequence": sequence,
        });
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(std::path::PathBuf::from(control_dir).join("host_reload.jsonl"))
        {
            let _ = writeln!(file, "{record}");
        }
    }
}

impl DaemonReloadEvents {
    fn failure_reason(failure: CatchUpFailure) -> ReloadReason {
        match failure.error {
            CatchUpError::Overflow { .. } => ReloadReason::EventBufferOverflow,
            CatchUpError::Cancelled { .. } => ReloadReason::DaemonStopping,
            CatchUpError::BarrierClosed { .. } | CatchUpError::FenceMismatch { .. } => {
                ReloadReason::ActiveGenerationChanged
            }
            _ => ReloadReason::CandidateCrashed,
        }
    }

    fn wait_ack(
        ack: super::delivery::ReloadDeliveryAck,
        deadline: Option<Instant>,
        cancellation: Option<&dyn crate::domain::CancellationSignal>,
    ) -> Result<(), ReloadReason> {
        loop {
            if cancellation.is_some_and(|signal| signal.is_cancelled()) {
                return Err(ReloadReason::DaemonStopping);
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(ReloadReason::CandidateCrashed);
            }
            match ack.recv_timeout(Duration::from_millis(10)) {
                Ok(result) => return result.map_err(Self::failure_reason),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(ReloadReason::DaemonStopping);
                }
            }
        }
    }
}

impl ReloadEventPort for DaemonReloadEvents {
    fn begin(
        &self,
        extension_id: &ExtensionId,
        generation: ExtensionProcessGeneration,
        capacity: NonZeroUsize,
    ) -> Result<ReloadFenceToken, ReloadReason> {
        let candidate_generation = generation
            .get()
            .checked_add(1)
            .map(ExtensionProcessGeneration::new)
            .ok_or(ReloadReason::ActiveGenerationChanged)?;
        let (delivery, ack) = {
            let _commit = self.publisher.commit_lock();
            let delivery = self
                .publisher
                .require_delivery(extension_id)
                .map_err(|_| ReloadReason::NotRunning)?;
            let cut = self
                .publisher
                .capture_cut()
                .map_err(|_| ReloadReason::DaemonStopping)?;
            let snapshot = self
                .state
                .read()
                .unwrap_or_else(|poison| poison.into_inner())
                .workspace_arc()
                .read()
                .unwrap_or_else(|poison| poison.into_inner())
                .snapshot()
                .files
                .into_iter()
                .map(|file| SnapshotEntry {
                    file_id: file.id,
                    path: file.path,
                })
                .collect();
            #[cfg(feature = "startup-test-hooks")]
            self.recorder.record(
                extension_id,
                candidate_generation,
                "fence",
                "arming",
                cut.sequence,
            );
            let ack = delivery.begin_reload(candidate_generation, snapshot, cut, capacity);
            #[cfg(feature = "startup-test-hooks")]
            self.recorder.record(
                extension_id,
                candidate_generation,
                "begin_reload_enqueued",
                "armed",
                cut.sequence,
            );
            (delivery, ack)
        };
        Self::wait_ack(ack, None, None)?;
        let fence = self.next_fence.fetch_add(1, Ordering::Relaxed);
        self.fences
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(
                fence,
                ReloadDeliveryState {
                    extension_id: extension_id.clone(),
                    candidate_generation,
                    delivery,
                },
            );
        Ok(ReloadFenceToken::new(fence))
    }

    fn catch_up(
        &self,
        fence: ReloadFenceToken,
        candidate: &dyn PreparedReloadCandidate,
        deadline: Instant,
        cancellation: &dyn crate::domain::CancellationSignal,
    ) -> Result<(), ReloadReason> {
        let state = self
            .fences
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&fence.get())
            .map(|state| (state.candidate_generation, Arc::clone(&state.delivery)))
            .ok_or(ReloadReason::DaemonStopping)?;
        if state.0 != candidate.generation() {
            return Err(ReloadReason::ActiveGenerationChanged);
        }
        Self::wait_ack(
            state
                .1
                .catch_up_reload(candidate.generation(), candidate.routing_instance()),
            Some(deadline),
            Some(cancellation),
        )
    }

    fn activate(
        &self,
        fence: ReloadFenceToken,
        activation: Arc<ReloadActivation>,
        cancellation: &dyn crate::domain::CancellationSignal,
    ) -> Result<(), ReloadReason> {
        let (extension_id, generation, delivery) = {
            let state = self
                .fences
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let state = state
                .get(&fence.get())
                .ok_or(ReloadReason::DaemonStopping)?;
            (
                state.extension_id.clone(),
                state.candidate_generation,
                Arc::clone(&state.delivery),
            )
        };
        #[cfg(not(feature = "startup-test-hooks"))]
        let _ = &extension_id;
        let ack = {
            let _commit = self.publisher.commit_lock();
            let ack = delivery.activate_reload(Arc::clone(&activation), generation);
            #[cfg(feature = "startup-test-hooks")]
            self.recorder.record(
                &extension_id,
                generation,
                "activate_enqueued",
                "marker",
                self.publisher
                    .capture_cut()
                    .map(|cut| cut.sequence)
                    .unwrap_or_default(),
            );
            ack
        };
        let result = Self::wait_ack(ack, Some(activation.deadline()), Some(cancellation));
        if result.is_ok() || activation.is_committed() {
            self.fences
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(&fence.get());
        }
        result
    }

    fn abort(&self, fence: ReloadFenceToken) {
        let state = self
            .fences
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&fence.get());
        if let Some(state) = state {
            let _ = Self::wait_ack(
                state.delivery.abort_reload(state.candidate_generation),
                None,
                None,
            );
            #[cfg(feature = "startup-test-hooks")]
            self.recorder.record(
                &state.extension_id,
                state.candidate_generation,
                "buffer_removed",
                "aborted",
                self.publisher
                    .capture_cut()
                    .map(|cut| cut.sequence)
                    .unwrap_or_default(),
            );
        }
    }
}

struct SystemReloadClock;

type ReloadComposition = (
    Arc<ReloadCoordinator>,
    Arc<ReloadRuntimeState>,
    Arc<DaemonReloadCandidates>,
    Arc<ExtensionCatchUpCoordinator>,
);

type SupervisorActivation = Arc<dyn Fn(WeakExtensionSlot) + Send + Sync>;

impl ReloadClock for SystemReloadClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn remaining(&self, deadline: Instant) -> Duration {
        deadline.saturating_duration_since(Instant::now())
    }
}

#[cfg(feature = "startup-test-hooks")]
struct HostReloadTransitionRecorder {
    registry: Arc<RwLock<ExtensionRegistry>>,
}

#[cfg(feature = "startup-test-hooks")]
impl HostReloadTransitionRecorder {
    fn record(&self, extension_id: &ExtensionId, milestone: &str, status: &str) {
        let Some(slot) = self
            .registry
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .extension_slot(extension_id)
        else {
            return;
        };
        let generation = slot.current_generation();
        let Some(control_dir) = std::env::var_os("TOWER_TEST_HELPER_CONTROL_DIR") else {
            return;
        };
        static RECORD_LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
        let _guard = RECORD_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let record = serde_json::json!({
            "milestone": milestone,
            "extension_id": extension_id.as_str(),
            "build_id": generation.build_id().as_str(),
            "generation": generation.generation().get(),
            "status": status,
        });
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(std::path::PathBuf::from(control_dir).join("host_reload.jsonl"))
        {
            let _ = writeln!(file, "{record}");
        }
    }
}

#[cfg(feature = "startup-test-hooks")]
impl ReloadTransitionObserver for HostReloadTransitionRecorder {
    fn admission_paused(&self, extension_id: &ExtensionId) {
        self.record(extension_id, "admission_pause_entered", "paused");
    }

    fn admission_restored(&self, extension_id: &ExtensionId) {
        self.record(extension_id, "admission_resumed", "resumed");
    }
}

fn compose_reload_coordinator(
    config: &TowerConfig,
    state: Arc<RwLock<EngineState>>,
    registry: Arc<RwLock<ExtensionRegistry>>,
    publisher: Arc<CommittedEventPublisher>,
) -> Result<ReloadComposition, ConfigError> {
    let runtime_state = Arc::new(ReloadRuntimeState::new());
    let candidates = Arc::new(DaemonReloadCandidates::default());
    let catch_up = Arc::new(ExtensionCatchUpCoordinator::new(
        Arc::clone(&publisher),
        Arc::new(extension_dependency_policy(config)),
    ));
    let coordinator = ReloadCoordinator::new(
        Arc::new(DaemonReloadTargets {
            registry: Arc::clone(&registry),
        }),
        Arc::clone(&candidates) as Arc<dyn ReloadCandidatePort>,
        Arc::new(DaemonReloadEvents {
            state,
            publisher,
            next_fence: AtomicU64::new(1),
            fences: Mutex::new(HashMap::new()),
            #[cfg(feature = "startup-test-hooks")]
            recorder: HostReloadDeliveryRecorder,
        }),
        Arc::new(SystemReloadClock),
        config.extensions.reload_bounds()?,
    )
    .with_registration(Arc::clone(&runtime_state) as Arc<dyn ReloadRegistration>);
    #[cfg(feature = "startup-test-hooks")]
    let coordinator =
        coordinator.with_transition_observer(Arc::new(HostReloadTransitionRecorder { registry }));
    Ok((Arc::new(coordinator), runtime_state, candidates, catch_up))
}

impl PreparedEngine {
    fn new(handle: EngineHandle) -> Self {
        Self {
            reload_runtime: ReloadRuntime::new(
                Arc::clone(&handle.reload_coordinator),
                Arc::clone(&handle.reload_runtime_state),
            ),
            handle: Mutex::new(Some(handle)),
        }
    }

    #[cfg(feature = "startup-test-hooks")]
    pub(crate) fn run_shutdown_reload_test_request(
        &self,
        name: &str,
        args: &serde_json::Value,
        cancellation: &dyn CancellationSignal,
    ) -> bool {
        let Some(control_dir) = std::env::var_os("TOWER_TEST_HELPER_CONTROL_DIR") else {
            return false;
        };
        if std::env::var_os("TOWER_TEST_RELOAD_ON_REQUEST").is_none()
            || name != "tower_test_helper_echo"
            || args.get("request").and_then(serde_json::Value::as_str)
                != Some("__tower_shutdown_reload_test__")
        {
            return false;
        }
        let control_dir = std::path::PathBuf::from(control_dir);
        let result = self.reload_runtime.coordinator.reload(
            &crate::application::extension_reload::ReloadRequest {
                extension_id: ExtensionId::new("test_helper"),
            },
            cancellation,
        );
        let reason = match result {
            Err(crate::application::extension_reload::ReloadError::Cancelled) => "cancelled",
            Err(_) => "internal",
            Ok(ref result) if result.reason == Some(ReloadReason::DaemonStopping) => {
                "daemon_stopping"
            }
            Ok(_) => "completed",
        };
        let record = serde_json::json!({
            "extension": "test_helper",
            "reason": reason,
        });
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(control_dir.join("reload_terminal.jsonl"))
        {
            let _ = writeln!(file, "{record}");
        }
        true
    }

    pub fn state(&self) -> Arc<RwLock<EngineState>> {
        Arc::clone(
            &self
                .handle
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .as_ref()
                .expect("prepared engine resources remain owned")
                .state,
        )
    }

    pub fn reload_coordinator(&self) -> Arc<ReloadCoordinator> {
        Arc::clone(&self.reload_runtime.coordinator)
    }

    pub fn dependency_snapshot(&self) -> Arc<DependencyIndexSnapshot> {
        self.state()
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .dependency_snapshot
            .load()
    }

    #[cfg(feature = "testing")]
    pub fn watcher_registered_root(&self) -> PathBuf {
        self.handle
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
            .expect("prepared engine resources remain owned")
            ._watcher
            .registered_root()
            .to_path_buf()
    }

    #[cfg(feature = "testing")]
    pub fn watcher_observed_paths(&self) -> Vec<PathBuf> {
        self.handle
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
            .expect("prepared engine resources remain owned")
            ._watcher
            .observed_paths()
    }

    #[cfg(feature = "testing")]
    pub fn watcher_barrier(&self) -> Result<(), WatcherError> {
        self.handle
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
            .expect("prepared engine resources remain owned")
            ._watcher
            .barrier()
    }

    #[cfg(feature = "testing")]
    pub fn committed_event_sequence(&self) -> u64 {
        self.state()
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .publication
            .as_ref()
            .expect("prepared daemon has a publication boundary")
            .capture_cut()
            .expect("prepared daemon publication remains open")
            .sequence
    }

    pub fn extension_registry(&self) -> Arc<RwLock<ExtensionRegistry>> {
        Arc::clone(
            &self
                .handle
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .as_ref()
                .expect("prepared engine resources remain owned")
                .ext_registry,
        )
    }

    pub fn rename_coordinator(&self) -> Arc<RenameCoordinator> {
        Arc::clone(
            &self
                .handle
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .as_ref()
                .expect("prepared engine resources remain owned")
                .rename_coordinator,
        )
    }

    pub fn diagnostics_reader(&self) -> Arc<dyn DiagnosticsReader> {
        Arc::clone(
            &self
                .handle
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .as_ref()
                .expect("prepared engine resources remain owned")
                .diag_reader,
        )
    }

    pub fn take_push_receiver(&self) -> Option<mpsc::Receiver<PushEvent>> {
        self.handle
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_mut()
            .and_then(|handle| handle.push_rx.take())
    }

    fn install_push_receiver(&self, receiver: mpsc::Receiver<PushEvent>) {
        if let Some(handle) = self
            .handle
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_mut()
        {
            handle.push_rx = Some(receiver);
        }
    }
}

#[derive(Clone)]
pub struct PreparationCancellation {
    cancelled: Arc<AtomicBool>,
}

impl PreparationCancellation {
    fn check(&self) -> Result<(), PreparationError> {
        if self.cancelled.load(Ordering::Acquire) {
            Err(PreparationError::Cancelled)
        } else {
            Ok(())
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

struct PreparationShared {
    published: Mutex<Option<Arc<PreparedEngine>>>,
    complete: Mutex<bool>,
    changed: Condvar,
    inventory_complete: Mutex<bool>,
    inventory_changed: Condvar,
}

pub struct EarlyDaemonContext {
    readiness: Arc<ReadinessController>,
    instrumentation: Arc<StartupInstrumentation>,
    workspace_root: std::path::PathBuf,
    queryable_projects: QueryableProjects,
    external_availability_timeout: Duration,
    opts: Mutex<Option<GlobalOpts>>,
    config: Mutex<Option<TowerConfig>>,
    shell_policy: Option<Arc<ShellConfig>>,
    shared: Arc<PreparationShared>,
    preparation_timeout: Option<Duration>,
    dependency_policy: Arc<ExtensionDependencyPolicy>,
}

impl EarlyDaemonContext {
    pub fn queryable_projects(&self) -> &QueryableProjects {
        &self.queryable_projects
    }

    pub fn external_availability_timeout(&self) -> Duration {
        self.external_availability_timeout
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn readiness(&self) -> Arc<ReadinessController> {
        Arc::clone(&self.readiness)
    }

    pub fn instrumentation_snapshot(&self) -> StartupInstrumentationSnapshot {
        self.instrumentation.snapshot()
    }

    pub fn preparation_timeout(&self) -> Option<Duration> {
        self.preparation_timeout
    }

    pub fn dependency_policy(&self) -> Arc<ExtensionDependencyPolicy> {
        Arc::clone(&self.dependency_policy)
    }

    pub fn shell_policy(&self) -> Option<Arc<ShellConfig>> {
        self.shell_policy.clone()
    }

    pub fn prepared_if_available(&self) -> Option<Arc<PreparedEngine>> {
        self.shared
            .published
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
            .cloned()
    }

    pub fn prepared_if_complete(&self) -> Option<Arc<PreparedEngine>> {
        if !*self
            .shared
            .complete
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
        {
            return None;
        }
        self.shared
            .published
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
            .cloned()
    }

    pub fn wait_prepared(
        &self,
        deadline: Option<Duration>,
    ) -> Result<Arc<PreparedEngine>, ReadinessWaitError> {
        self.readiness
            .wait_until_ready(CapabilityDependency::Workspace, deadline)?;
        self.shared
            .published
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
            .cloned()
            .ok_or(ReadinessWaitError::Failed {
                dependency: CapabilityDependency::Workspace,
                failure_class: StartupFailureClass::Cancelled,
            })
    }

    pub fn wait_preparation_complete(
        &self,
        deadline: Option<Duration>,
    ) -> Result<Arc<PreparedEngine>, ReadinessWaitError> {
        self.wait_for_completion(&self.shared.complete, &self.shared.changed, deadline)?;
        self.wait_prepared(Some(Duration::ZERO))
    }

    pub fn wait_extension_inventory(
        &self,
        deadline: Option<Duration>,
    ) -> Result<Arc<PreparedEngine>, ReadinessWaitError> {
        self.wait_for_completion(
            &self.shared.inventory_complete,
            &self.shared.inventory_changed,
            deadline,
        )?;
        self.wait_prepared(Some(Duration::ZERO))
    }

    fn wait_for_completion(
        &self,
        complete: &Mutex<bool>,
        changed: &Condvar,
        deadline: Option<Duration>,
    ) -> Result<(), ReadinessWaitError> {
        let complete = complete.lock().unwrap_or_else(|poison| poison.into_inner());
        let timed_out = if let Some(deadline) = deadline {
            let (complete, timeout) = changed
                .wait_timeout_while(complete, deadline, |complete| !*complete)
                .unwrap_or_else(|poison| poison.into_inner());
            !*complete && timeout.timed_out()
        } else {
            let complete = changed
                .wait_while(complete, |complete| !*complete)
                .unwrap_or_else(|poison| poison.into_inner());
            !*complete
        };
        if timed_out {
            return Err(ReadinessWaitError::Timeout {
                dependency: CapabilityDependency::Workspace,
                phase: StartupPhase::ExtensionsDiscovering,
            });
        }
        Ok(())
    }

    pub fn release_prepared(&self) {
        if let Some(prepared) = self.prepared_if_available() {
            prepared.reload_runtime.cancel_and_join();
            #[cfg(feature = "startup-test-hooks")]
            if std::env::var_os("TOWER_TEST_RELOAD_ON_REQUEST").is_some()
                && let Some(control_dir) = std::env::var_os("TOWER_TEST_HELPER_CONTROL_DIR")
            {
                let control_dir = std::path::PathBuf::from(control_dir);
                let _ = std::fs::write(control_dir.join("prepared_release_entered"), []);
                while control_dir.is_dir()
                    && !control_dir.join("prepared_release_continue").is_file()
                {
                    std::thread::yield_now();
                }
            }
        }
        self.shared
            .published
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
    }
}

pub struct PreparationHandle {
    cancellation: PreparationCancellation,
    readiness: Arc<ReadinessController>,
    shared: Arc<PreparationShared>,
    worker: Option<JoinHandle<Result<Arc<PreparedEngine>, PreparationError>>>,
}

impl PreparationHandle {
    pub fn cancel(&self) {
        self.cancellation.cancel();
        let prepared = self
            .shared
            .published
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(prepared) = prepared
            && let Some(publisher) = &prepared
                .state()
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .publication
        {
            publisher.cancel_deliveries();
        }
    }

    pub fn wait_workspace_ready(
        &self,
        deadline: Duration,
    ) -> Result<Arc<PreparedEngine>, ReadinessWaitError> {
        self.readiness
            .wait_until_ready(CapabilityDependency::Workspace, deadline)?;
        self.shared
            .published
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
            .cloned()
            .ok_or(ReadinessWaitError::Failed {
                dependency: CapabilityDependency::Workspace,
                failure_class: StartupFailureClass::Cancelled,
            })
    }

    pub fn join(mut self) -> Result<Arc<PreparedEngine>, PreparationError> {
        self.join_worker()
    }

    fn join_worker(&mut self) -> Result<Arc<PreparedEngine>, PreparationError> {
        let Some(worker) = self.worker.take() else {
            return self
                .shared
                .published
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .as_ref()
                .cloned()
                .ok_or(PreparationError::Cancelled);
        };
        // Never detach a thread holding storage or extension resources. Reload,
        // scan, watcher waits and replay now observe this handle's cancellation;
        // an already entered OS syscall/durable commit must finish before join.
        worker.join().unwrap_or(Err(PreparationError::Cancelled))
    }
}

impl Drop for PreparationHandle {
    fn drop(&mut self) {
        if self.worker.is_some() {
            self.cancel();
            let _ = self.join_worker();
        }
    }
}

pub fn build_early_context(
    opts: &GlobalOpts,
    config: TowerConfig,
    owner: &WorkspaceDaemonOwner,
) -> Result<EarlyDaemonContext, PreparationError> {
    let shell_policy = config.shell.enabled_policy().cloned().map(Arc::new);
    let preparation_timeout = config.daemon.preparation_timeout();
    let dependency_policy = Arc::new(extension_dependency_policy(&config));
    let workspace_root = resolve_workspace_root(opts);
    let queryable_projects = config.projects.queryable().clone();
    let external_availability_timeout = config.projects.external_availability_timeout();
    emit_lsp_startup_diagnostics(&config, &workspace_root);
    let readiness = Arc::new(ReadinessController::new(owner.generation()));
    let instrumentation = Arc::new(StartupInstrumentation::new());
    instrumentation
        .record_phase(StartupPhase::OwnershipAcquired, Duration::ZERO)
        .map_err(|_| PreparationError::Storage)?;
    readiness
        .transition_daemon(DaemonLifecycle::Starting {
            phase: StartupPhase::TransportBound,
        })
        .map_err(|_| PreparationError::Storage)?;
    instrumentation
        .record_phase(StartupPhase::TransportBound, Duration::ZERO)
        .map_err(|_| PreparationError::Storage)?;
    Ok(EarlyDaemonContext {
        readiness,
        instrumentation,
        workspace_root,
        queryable_projects,
        external_availability_timeout,
        opts: Mutex::new(Some(GlobalOpts {
            workspace_dir: opts.workspace_dir.clone(),
            extensions_dir: opts.extensions_dir.clone(),
        })),
        config: Mutex::new(Some(config)),
        shell_policy,
        shared: Arc::new(PreparationShared {
            published: Mutex::new(None),
            complete: Mutex::new(false),
            changed: Condvar::new(),
            inventory_complete: Mutex::new(false),
            inventory_changed: Condvar::new(),
        }),
        preparation_timeout,
        dependency_policy,
    })
}

pub fn start_workspace_preparation(
    context: Arc<EarlyDaemonContext>,
) -> Result<PreparationHandle, PreparationError> {
    let cancellation = PreparationCancellation {
        cancelled: Arc::new(AtomicBool::new(false)),
    };
    let worker_cancellation = cancellation.clone();
    let readiness = context.readiness();
    let worker_readiness = Arc::clone(&readiness);
    let shared = Arc::clone(&context.shared);
    let worker_shared = Arc::clone(&shared);
    let opts = context
        .opts
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .take()
        .ok_or(PreparationError::Storage)?;
    let config = context
        .config
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .take()
        .ok_or(PreparationError::Storage)?;
    let instrumentation = Arc::clone(&context.instrumentation);
    let worker = std::thread::Builder::new()
        .name("workspace-preparation".to_owned())
        .spawn(move || {
            let result = run_workspace_preparation(
                &opts,
                config,
                &worker_readiness,
                &worker_shared,
                &worker_cancellation,
                &instrumentation,
            );
            if let Err(error) = &result {
                publish_preparation_failure(&worker_readiness, failure_class(error));
            }
            *worker_shared
                .complete
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = true;
            worker_shared.changed.notify_all();
            *worker_shared
                .inventory_complete
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = true;
            worker_shared.inventory_changed.notify_all();
            result
        })
        .map_err(|_| PreparationError::Storage)?;
    Ok(PreparationHandle {
        cancellation,
        readiness,
        shared,
        worker: Some(worker),
    })
}

struct WorkspacePreparation {
    handle: EngineHandle,
    ext_ast_index: Arc<dyn AstIndexPort + Send + Sync>,
    format_queue: SharedFormatQueue,
}

/// Own persisted workspace assembly through the watcher barrier. Extension
/// discovery and capability publication remain in the startup coordinator.
fn prepare_workspace_resources(
    opts: &GlobalOpts,
    config: &TowerConfig,
    readiness: &ReadinessController,
    cancellation: &PreparationCancellation,
    instrumentation: &StartupInstrumentation,
    publisher: Arc<CommittedEventPublisher>,
) -> Result<WorkspacePreparation, PreparationError> {
    readiness
        .transition_daemon(DaemonLifecycle::Starting {
            phase: StartupPhase::StorageOpening,
        })
        .map_err(|_| PreparationError::Storage)?;
    let phase_started = Instant::now();
    let workspace_root = resolve_workspace_root(opts);
    let (agent_memory_storage, agent_memory_init) =
        host_memory_configuration(&workspace_root, &config.agent_memory)
            .map_err(|_| PreparationError::Storage)?;
    let agent_memory = AgentMemoryRuntime::new(agent_memory_storage, agent_memory_init);
    #[cfg(feature = "startup-test-hooks")]
    let startup_test_hooks = StartupTestHooks::for_workspace(&workspace_root);
    let storage_result = SledStorageAdapter::open_cancellable(
        &workspace_root.join(".tower/db"),
        &cancellation.cancelled,
    );
    cancellation.check()?;
    let (mut storage, workspace, index) = storage_result.map_err(|_| PreparationError::Storage)?;
    record_preparation_stage_trace(opts, "storage_open_reload");
    let (workspace_events, event_store) = compose_workspace_events(
        &workspace_root,
        config,
        &storage,
        &publisher,
        Arc::new(crate::adapters::workspace_event::SystemClock::new()),
    )
    .map_err(|error| {
        let _ = writeln!(std::io::stderr(), "tower: {error}");
        PreparationError::Storage
    })?;
    let workspace_before_reconciliation = workspace.snapshot();
    cancellation.check()?;
    instrumentation
        .record_phase(StartupPhase::StorageOpening, phase_started.elapsed())
        .map_err(|_| PreparationError::Storage)?;
    #[cfg(feature = "startup-test-hooks")]
    let rewrite_counter = storage.reconciliation_rewrite_counter();
    #[cfg(feature = "startup-test-hooks")]
    let rewrite_count_before_prepare = rewrite_counter.snapshot();
    let ext_ast_index = ast_index_for_workspace(&workspace_root);
    let (format_queue, echo_set) = format_queue_for_workspace(&workspace_root, config);
    let ext_registry = Arc::new(RwLock::new(ExtensionRegistry::new()));
    readiness
        .transition_daemon(DaemonLifecycle::Starting {
            phase: StartupPhase::WorkspaceReconciling,
        })
        .map_err(|_| PreparationError::Reconciliation)?;
    let phase_started = Instant::now();
    #[cfg(feature = "startup-test-hooks")]
    let (workspace_load, mut reconciliation_metrics) = collect_reconciliation_metrics(|| {
        load_workspace_index(
            &workspace_root,
            &mut storage,
            workspace,
            index,
            Some(&cancellation.cancelled),
            &startup_test_hooks,
        )
    });
    #[cfg(not(feature = "startup-test-hooks"))]
    let workspace_load = load_workspace_index(
        &workspace_root,
        &mut storage,
        workspace,
        index,
        Some(&cancellation.cancelled),
    );
    let WorkspaceLoadResult {
        workspace,
        index,
        reconciliation,
    } = {
        cancellation.check()?;
        workspace_load
    }
    .map_err(|_| PreparationError::Reconciliation)?;
    repair_startup_events(
        &event_store,
        &workspace_before_reconciliation,
        &workspace.snapshot(),
        &workspace_events,
    )
    .map_err(|error| {
        let _ = writeln!(std::io::stderr(), "tower: {error}");
        PreparationError::Reconciliation
    })?;
    // Metadata-only test evidence: this is deliberately adjacent to the real
    // durable reconciliation, not synthesized by the test harness.
    record_preparation_stage_trace(opts, "workspace_event_repair");
    cancellation.check()?;
    instrumentation
        .record_phase(StartupPhase::WorkspaceReconciling, phase_started.elapsed())
        .map_err(|_| PreparationError::Reconciliation)?;
    let _ = writeln!(
        std::io::stderr(),
        "tower: reconciled index — {} added, {} removed, {} unchanged",
        reconciliation.added,
        reconciliation.removed,
        reconciliation.unchanged
    );
    let storage_for_watcher = storage.try_clone();
    let dependency_source = Arc::new(
        FsDependencySource::new(
            config.dependencies.roots.clone(),
            workspace_root.clone(),
            config.dependencies.ignore.clone(),
        )
        .map_err(|_| PreparationError::DependencyIndex)?,
    );
    let dependency_snapshot = Arc::new(
        dependency_source
            .build_snapshot(&config.dependencies.limits)
            .map_err(|error| {
                let _ = writeln!(
                    std::io::stderr(),
                    "tower: dependency index preparation failed: {error}"
                );
                PreparationError::DependencyIndex
            })?,
    );
    let mut engine_state = EngineState::new_with_workspace_events(
        workspace,
        index,
        Box::new(storage),
        Box::new(RealFs::new(&workspace_root)),
        Arc::clone(&workspace_events.use_case),
    );
    engine_state.publication = Some(Arc::clone(&publisher));
    let state = Arc::new(RwLock::new(engine_state));
    {
        let mut state = state.write().map_err(|_| PreparationError::Storage)?;
        state.configure_dependency_index(
            dependency_source,
            config.dependencies.limits,
            dependency_snapshot,
        );
    }
    inject_extension_host(&state, &ext_registry).map_err(|_| PreparationError::Storage)?;
    let (reload_coordinator, reload_runtime_state, reload_candidates, extension_catch_up) =
        compose_reload_coordinator(
            config,
            Arc::clone(&state),
            Arc::clone(&ext_registry),
            Arc::clone(&publisher),
        )
        .map_err(|_| PreparationError::ExtensionDiscovery)?;
    let rename_coordinator = Arc::new(RenameCoordinator::default());
    let watcher = start_watcher(
        &workspace_root,
        &state,
        storage_for_watcher,
        &ext_registry,
        echo_set,
        Arc::clone(&rename_coordinator),
        Some(Arc::clone(&cancellation.cancelled)),
    )
    .map_err(|_| PreparationError::WatcherRegistration)?;
    record_preparation_stage_trace(opts, "watcher_registration");
    readiness
        .transition_daemon(DaemonLifecycle::Starting {
            phase: StartupPhase::WatcherCatchingUp,
        })
        .map_err(|_| PreparationError::WatcherCatchUp)?;
    let phase_started = Instant::now();
    cancellation.check()?;
    let catch_up = watcher.request_catch_up();
    cancellation.check()?;
    catch_up.map_err(|_| PreparationError::WatcherCatchUp)?;
    record_preparation_stage_trace(opts, "watcher_catch_up");
    let barrier = watcher.barrier();
    cancellation.check()?;
    barrier.map_err(|_| PreparationError::WatcherBarrier)?;
    record_preparation_stage_trace(opts, "watcher_barrier");
    cancellation.check()?;
    instrumentation
        .record_phase(StartupPhase::WatcherCatchingUp, phase_started.elapsed())
        .map_err(|_| PreparationError::WatcherBarrier)?;
    #[cfg(feature = "startup-test-hooks")]
    if startup_test_hooks.emit_reconciliation_metrics {
        reconciliation_metrics = with_storage_rewrite_delta(
            reconciliation_metrics,
            rewrite_count_before_prepare,
            rewrite_counter.snapshot(),
        );
        emit_reconciliation_metrics(reconciliation_metrics);
    }
    let handle = EngineHandle {
        state: Arc::clone(&state),
        ext_registry: Arc::clone(&ext_registry),
        push_rx: None,
        diag_reader: Arc::new(NoOpDiagnosticsReader),
        rename_coordinator,
        agent_memory,
        reload_coordinator,
        reload_runtime_state,
        reload_candidates,
        extension_catch_up,
        workspace_event_use_case: Arc::clone(&workspace_events.use_case),
        _workspace_event_publisher: publisher,
        _watcher: watcher,
    };
    Ok(WorkspacePreparation {
        handle,
        ext_ast_index,
        format_queue,
    })
}

fn run_workspace_preparation(
    opts: &GlobalOpts,
    mut config: TowerConfig,
    readiness: &Arc<ReadinessController>,
    shared: &Arc<PreparationShared>,
    cancellation: &PreparationCancellation,
    instrumentation: &StartupInstrumentation,
) -> Result<Arc<PreparedEngine>, PreparationError> {
    // Every authoritative producer and per-extension FIFO owner shares this
    // generation-local publication boundary.
    let publisher = Arc::new(CommittedEventPublisher::new(
        readiness.snapshot().generation,
    ));
    if cancellation.cancelled.load(Ordering::Acquire) {
        publish_preparation_failure(readiness, StartupFailureClass::Cancelled);
        return Err(PreparationError::Cancelled);
    }
    if let Err(error) = preparation_test_barrier(cancellation, "before-reconciliation-commit") {
        publish_preparation_failure(readiness, failure_class(&error));
        return Err(error);
    }
    if let Some(error) = injected_preparation_failure() {
        publish_preparation_failure(readiness, failure_class(&error));
        return Err(error);
    }
    let WorkspacePreparation {
        handle,
        ext_ast_index,
        format_queue,
    } = prepare_workspace_resources(
        opts,
        &config,
        readiness,
        cancellation,
        instrumentation,
        Arc::clone(&publisher),
    )?;
    install_agent_memory_init(&mut config, handle.agent_memory.initialization())
        .map_err(|_| PreparationError::ExtensionDiscovery)?;
    let agent_memory_storage = handle.agent_memory.storage();
    let workspace_root = resolve_workspace_root(opts);
    let state = Arc::clone(&handle.state);
    let ext_registry = Arc::clone(&handle.ext_registry);
    let reload_candidates = Arc::clone(&handle.reload_candidates);
    let extension_catch_up = Arc::clone(&handle.extension_catch_up);
    if cancellation.cancelled.load(Ordering::Acquire) {
        drop(handle);
        publish_preparation_failure(readiness, StartupFailureClass::Cancelled);
        return Err(PreparationError::Cancelled);
    }
    let prepared = Arc::new(PreparedEngine::new(handle));
    *shared
        .published
        .lock()
        .unwrap_or_else(|poison| poison.into_inner()) = Some(Arc::clone(&prepared));
    shared.changed.notify_all();
    readiness
        .transition_capability(CapabilityDependency::Workspace, CapabilityReadiness::Ready)
        .map_err(|_| PreparationError::WatcherBarrier)?;
    readiness
        .transition_daemon(DaemonLifecycle::Starting {
            phase: StartupPhase::ExtensionsDiscovering,
        })
        .map_err(|_| PreparationError::ExtensionDiscovery)?;
    let phase_started = Instant::now();
    preparation_test_barrier(cancellation, "before-extension-discovery")?;
    record_preparation_stage_trace(opts, "extension_discovery");
    let push_rx = load_extension_registry(
        opts,
        &workspace_root,
        &config,
        &state,
        &ext_registry,
        ext_ast_index,
        format_queue,
        agent_memory_storage,
        &reload_candidates,
        &extension_catch_up,
        Some(&cancellation.cancelled),
    )
    .map_err(|_| PreparationError::ExtensionDiscovery)?;
    cancellation.check()?;
    prepared.install_push_receiver(push_rx);
    instrumentation
        .record_phase(StartupPhase::ExtensionsDiscovering, phase_started.elapsed())
        .map_err(|_| PreparationError::ExtensionDiscovery)?;
    register_extension_readiness(&config, readiness, &ext_registry, &publisher)
        .map_err(|_| PreparationError::ExtensionDiscovery)?;
    readiness
        .transition_daemon(DaemonLifecycle::Starting {
            phase: StartupPhase::CapabilitiesCatchingUp,
        })
        .map_err(|_| PreparationError::ExtensionDiscovery)?;
    // Discovery is complete independently of replay. Resolve absent families
    // before inventory waiters classify optional semantic dependencies.
    readiness
        .close_discovery()
        .map_err(|_| PreparationError::ExtensionDiscovery)?;
    *shared
        .inventory_complete
        .lock()
        .unwrap_or_else(|poison| poison.into_inner()) = true;
    shared.inventory_changed.notify_all();
    if let Err(error) = preparation_test_barrier(cancellation, "capability-catch-up-blocked") {
        publish_preparation_failure(readiness, failure_class(&error));
        return Err(error);
    }
    let phase_started = Instant::now();
    let capabilities_ready = drive_extension_catch_up(
        &config,
        readiness,
        &publisher,
        &ext_registry,
        cancellation,
        instrumentation,
    )
    .map_err(|_| PreparationError::ExtensionDiscovery)?;
    if capabilities_ready {
        instrumentation
            .record_phase(
                StartupPhase::CapabilitiesCatchingUp,
                phase_started.elapsed(),
            )
            .map_err(|_| PreparationError::ExtensionDiscovery)?;
    }
    let _ = readiness.close_discovery();
    record_authoritative_preparation_stage_trace(opts);
    Ok(prepared)
}

fn extension_dependency_policy(config: &TowerConfig) -> ExtensionDependencyPolicy {
    let mut dependencies: HashMap<ExtensionId, CapabilityDependency> = [
        (ExtensionId::new("ast"), CapabilityDependency::Ast),
        (ExtensionId::new("lsp"), CapabilityDependency::Lsp),
        (
            ExtensionId::new("semantic_context"),
            CapabilityDependency::SemanticContext,
        ),
    ]
    .into_iter()
    .collect();
    dependencies.extend(
        config
            .extensions
            .readiness
            .iter()
            .map(|(identity, family)| {
                let dependency = match family {
                    crate::adapters::config::ReadinessFamily::Ast => CapabilityDependency::Ast,
                    crate::adapters::config::ReadinessFamily::Lsp => CapabilityDependency::Lsp,
                    crate::adapters::config::ReadinessFamily::SemanticContext => {
                        CapabilityDependency::SemanticContext
                    }
                };
                (ExtensionId::new(identity), dependency)
            }),
    );
    let readiness_controls = config
        .extensions
        .readiness_controls
        .iter()
        .map(|(identity, controls)| {
            let mut controls: HashSet<String> = controls.iter().cloned().collect();
            controls.insert("_tower_catch_up_fence".to_owned());
            (ExtensionId::new(identity), controls)
        })
        .collect();
    ExtensionDependencyPolicy::new(dependencies, readiness_controls)
}

fn loaded_extension_ids(registry: &Arc<RwLock<ExtensionRegistry>>) -> HashSet<ExtensionId> {
    registry
        .read()
        .unwrap_or_else(|poison| poison.into_inner())
        .declared_tools()
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

fn register_extension_readiness(
    config: &TowerConfig,
    readiness: &ReadinessController,
    registry: &Arc<RwLock<ExtensionRegistry>>,
    publisher: &CommittedEventPublisher,
) -> Result<(), ()> {
    let mut loaded = loaded_extension_ids(registry);
    // A successfully initialized extension can declare zero tools. Its delivery
    // owner still establishes its identity and must not bypass control validation.
    loaded.extend(
        extension_dependency_bindings(config)
            .into_keys()
            .filter(|id| publisher.delivery(id).is_some()),
    );
    for (extension_id, dependency) in extension_dependency_bindings(config) {
        if !loaded.contains(&extension_id) {
            continue;
        }
        readiness
            .register_extension(extension_id.clone(), dependency)
            .map_err(|_| ())?;
        let declarations = registry
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .declared_tools();
        let controls_valid = config
            .extensions
            .readiness_controls
            .get(extension_id.as_str())
            .is_none_or(|controls| {
                controls.iter().all(|control| {
                    declarations
                        .iter()
                        .any(|(id, tool)| id == &extension_id && tool.name == *control)
                })
            });
        readiness
            .transition_extension(
                &extension_id,
                if controls_valid {
                    CapabilityReadiness::Preparing {
                        phase: StartupPhase::CapabilitiesCatchingUp,
                    }
                } else {
                    CapabilityReadiness::Failed {
                        failure_class: StartupFailureClass::ExtensionProtocol,
                    }
                },
            )
            .map_err(|_| ())?;
    }
    Ok(())
}

fn extension_dependency_bindings(
    config: &TowerConfig,
) -> HashMap<ExtensionId, CapabilityDependency> {
    let mut bindings = HashMap::from([
        (ExtensionId::new("ast"), CapabilityDependency::Ast),
        (ExtensionId::new("lsp"), CapabilityDependency::Lsp),
        (
            ExtensionId::new("semantic_context"),
            CapabilityDependency::SemanticContext,
        ),
    ]);
    if config.lsp.servers.is_empty() {
        bindings.remove(&ExtensionId::new("lsp"));
    }
    for (identity, family) in &config.extensions.readiness {
        bindings.insert(
            ExtensionId::new(identity),
            match family {
                crate::adapters::config::ReadinessFamily::Ast => CapabilityDependency::Ast,
                crate::adapters::config::ReadinessFamily::Lsp => CapabilityDependency::Lsp,
                crate::adapters::config::ReadinessFamily::SemanticContext => {
                    CapabilityDependency::SemanticContext
                }
            },
        );
    }
    bindings
}

fn drive_extension_catch_up(
    config: &TowerConfig,
    readiness: &ReadinessController,
    publisher: &Arc<CommittedEventPublisher>,
    registry: &Arc<RwLock<ExtensionRegistry>>,
    cancellation: &PreparationCancellation,
    instrumentation: &StartupInstrumentation,
) -> Result<bool, ()> {
    // Every epoch has its own FIFO owner and deadline. A blocked AST fence
    // cannot prevent a ready LSP epoch (or vice versa) from being published.
    std::thread::scope(|scope| {
        let workers: Vec<_> = extension_dependency_bindings(config).into_keys()
            .filter(|id| publisher.delivery(id).is_some())
            .map(|id| scope.spawn(move || {
                let delivery = publisher.require_delivery(&id).map_err(|_| ())?;
                if readiness.snapshot().extensions.iter().any(|extension| extension.extension_id == id
                    && matches!(extension.readiness, CapabilityReadiness::Failed { .. })) {
                    delivery.cancel();
                    return Ok(false);
                }
                let started = Instant::now();
                let target = {
                    let _commit = publisher.commit_lock();
                    delivery.cut()
                };
                let result = loop {
                    if cancellation.cancelled.load(Ordering::Acquire) {
                        break Err((0, CatchUpFailure::protocol(id.clone(), CatchUpError::Cancelled { extension_id: id.clone() })));
                    }
                    match target.recv_timeout(Duration::from_millis(10)) {
                        Ok(result) => break result,
                        Err(mpsc::RecvTimeoutError::Timeout) => {},
                        Err(mpsc::RecvTimeoutError::Disconnected) => break Err((0, CatchUpFailure::protocol(id.clone(), CatchUpError::BarrierClosed { extension_id: id.clone() }))),
                    }
                };
                    let (delivered_events, mut failure) = match result {
                        Ok(count) => (count, None),
                        Err((count, fault)) => (count, Some(fault)),
                    };
                let supervision_timeout = config.extensions.request_timeout().map(|host| {
                    if id.as_str() == "semantic_context" {
                        config
                            .semantic_context
                            .timeouts
                            .reindex_ms
                            .and_then(|budget_ms| {
                                Duration::from_millis(budget_ms)
                                    .checked_add(Duration::from_secs(5))
                            })
                            .map_or(host, |operation| host.max(operation))
                    } else {
                        host
                    }
                });
                let deadline = supervision_timeout.and_then(|timeout| Instant::now().checked_add(timeout));
                while failure.is_none() {
                    if cancellation.cancelled.load(Ordering::Acquire) {
                        failure = Some(CatchUpFailure::protocol(id.clone(), CatchUpError::Cancelled { extension_id: id.clone() }));
                        break;
                    }
                    let response = registry.read().unwrap_or_else(|p| p.into_inner())
                        .invoke_extension(&id, "_tower_catch_up_fence", serde_json::json!({"epoch": 1, "delivered_events": delivered_events}), &crate::domain::NeverCancelled);
                    match classify_runtime_fence(&id, response, delivered_events, deadline.is_some_and(|deadline| Instant::now() >= deadline)) {
                        Ok(true) => break,
                        Ok(false) => std::thread::park_timeout(Duration::from_millis(10)),
                        Err(class) => failure = Some(class),
                    }
                }
                instrumentation.record_extension_replay(id.clone(), delivered_events, started.elapsed(), failure.as_ref().map(|failure| failure.failure_class)).map_err(|_| ())?;
                {
                    let _commit = publisher.commit_lock();
                    match &failure {
                        None => {
                            delivery.activate();
                            readiness.transition_extension(&id, CapabilityReadiness::Ready).map_err(|_| ())?;
                        }
                        Some(failure) => {
                            delivery.cancel();
                            let _ = readiness.transition_extension(&id, CapabilityReadiness::Failed { failure_class: failure.failure_class });
                        }
                    }
                }

                Ok::<bool, ()>(failure.is_none())
            })).collect();
        let mut all_ready = true;
        for worker in workers {
            all_ready &= worker.join().map_err(|_| ())??;
        }
        Ok(all_ready)
    })
}

fn classify_runtime_fence(
    id: &ExtensionId,
    response: Result<serde_json::Value, InvokeError>,
    target: u64,
    expired: bool,
) -> Result<bool, CatchUpFailure> {
    let value = match response {
        Ok(value) => value,
        Err(InvokeError::ToolNotFound(_)) => {
            return Err(CatchUpFailure::protocol(
                id.clone(),
                CatchUpError::FenceUnsupported {
                    extension_id: id.clone(),
                },
            ));
        }
        Err(InvokeError::Fault(fault)) => return Err(CatchUpFailure::delivery(id.clone(), &fault)),
        Err(InvokeError::Application(_)) | Err(InvokeError::Cancelled) => {
            return Err(CatchUpFailure::protocol(
                id.clone(),
                CatchUpError::FenceMismatch {
                    extension_id: id.clone(),
                },
            ));
        }
    };
    classify_fence_response(Ok(value), target, expired).map_err(|class| {
        if class == StartupFailureClass::ExtensionTimeout {
            CatchUpFailure::delivery(
                id.clone(),
                &ExtensionFault::Timeout {
                    detail: extension_protocol::TimeoutDetail {
                        operation: "catch_up".into(),
                        layer: "daemon".into(),
                        budget_ms: 0,
                    },
                },
            )
        } else {
            CatchUpFailure::protocol(
                id.clone(),
                CatchUpError::FenceMismatch {
                    extension_id: id.clone(),
                },
            )
        }
    })
}

fn classify_fence_response(
    response: Result<serde_json::Value, InvokeError>,
    target: u64,
    expired: bool,
) -> Result<bool, StartupFailureClass> {
    let response = response.map_err(|error| catch_up_failure_class(Some(&error)))?;
    let epoch = response.get("epoch").and_then(serde_json::Value::as_u64);
    let count = response
        .get("processed_events")
        .and_then(serde_json::Value::as_u64);
    if epoch != Some(1) {
        return Err(StartupFailureClass::ExtensionProtocol);
    }
    match (
        response.get("ready").and_then(serde_json::Value::as_bool),
        count,
    ) {
        (Some(true), Some(count)) if count == target => Ok(true),
        (Some(false), Some(count)) if count <= target => {
            if expired {
                Err(StartupFailureClass::ExtensionTimeout)
            } else {
                Ok(false)
            }
        }
        _ => Err(StartupFailureClass::ExtensionProtocol),
    }
}

fn catch_up_failure_class(error: Option<&InvokeError>) -> StartupFailureClass {
    match error {
        Some(InvokeError::Fault(ExtensionFault::Timeout { .. })) => {
            StartupFailureClass::ExtensionTimeout
        }
        Some(InvokeError::Fault(ExtensionFault::Crashed { .. })) => {
            StartupFailureClass::ExtensionCrash
        }
        Some(InvokeError::Fault(
            ExtensionFault::ProtocolError { .. } | ExtensionFault::Quarantined,
        ))
        | Some(InvokeError::Application(_) | InvokeError::ToolNotFound(_))
        | Some(InvokeError::Cancelled)
        | None => StartupFailureClass::ExtensionProtocol,
    }
}

fn preparation_test_barrier(
    cancellation: &PreparationCancellation,
    expected_barrier: &str,
) -> Result<(), PreparationError> {
    #[cfg(not(feature = "startup-test-hooks"))]
    let _ = (cancellation, expected_barrier);
    #[cfg(feature = "startup-test-hooks")]
    {
        use std::io::{BufRead as _, Write as _};
        let Ok(barrier) = env::var("TOWER_TEST_PREPARATION_BARRIER") else {
            return Ok(());
        };
        if barrier != expected_barrier && barrier != "fail-reconciliation" {
            return Ok(());
        }
        if barrier == "fail-reconciliation" && expected_barrier != "before-reconciliation-commit" {
            return Ok(());
        }
        if env::var("TOWER_TEST_PREPARATION_HANDSHAKE").as_deref() != Ok("stdio") {
            return Ok(());
        }
        println!("transport-bound:{barrier}");
        let _ = std::io::stdout().flush();
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let mut command = String::new();
            let _ = std::io::stdin().lock().read_line(&mut command);
            let _ = tx.send(command);
        });
        while !cancellation.cancelled.load(Ordering::Acquire) {
            if rx.recv_timeout(Duration::from_millis(25)).is_ok() {
                return if barrier == "fail-reconciliation" {
                    Err(PreparationError::Reconciliation)
                } else {
                    Ok(())
                };
            }
        }
        Err(PreparationError::Cancelled)
    }
    #[cfg(not(feature = "startup-test-hooks"))]
    Ok(())
}

fn publish_preparation_failure(readiness: &ReadinessController, class: StartupFailureClass) {
    let _ = readiness.transition_capability(
        CapabilityDependency::Workspace,
        CapabilityReadiness::Failed {
            failure_class: class,
        },
    );
}

fn failure_class(error: &PreparationError) -> StartupFailureClass {
    match error {
        PreparationError::Cancelled => StartupFailureClass::Cancelled,
        PreparationError::Storage => StartupFailureClass::Storage,
        PreparationError::Reconciliation | PreparationError::DependencyIndex => {
            StartupFailureClass::Reconciliation
        }
        PreparationError::WatcherRegistration
        | PreparationError::WatcherCatchUp
        | PreparationError::WatcherBarrier => StartupFailureClass::Watcher,
        PreparationError::ExtensionDiscovery => StartupFailureClass::ExtensionProtocol,
    }
}

fn injected_preparation_failure() -> Option<PreparationError> {
    // A second, test-only sentinel prevents production processes from honoring
    // an accidentally inherited failure selector.
    env::var_os("TOWER_TEST_EXPECTED_PREPARATION_ERROR")?;
    match env::var("TOWER_TEST_PREPARATION_FAILURE").ok()?.as_str() {
        "cancelled" => Some(PreparationError::Cancelled),
        "storage" => Some(PreparationError::Storage),
        "reconciliation" => Some(PreparationError::Reconciliation),
        "watcher_registration" => Some(PreparationError::WatcherRegistration),
        "watcher_catch_up" => Some(PreparationError::WatcherCatchUp),
        "watcher_barrier" => Some(PreparationError::WatcherBarrier),
        "extension_discovery" => Some(PreparationError::ExtensionDiscovery),
        _ => None,
    }
}

fn record_preparation_stage_trace(opts: &GlobalOpts, stage: &str) {
    if env::var_os("TOWER_TEST_STAGE_TRACE_CHILD").is_none() {
        return;
    }
    let Some(path) = env::var_os("TOWER_TEST_PREPARATION_STAGE_TRACE") else {
        return;
    };
    if env::var_os("TOWER_TEST_WORKSPACE").as_deref()
        != opts.workspace_dir.as_deref().map(Path::as_os_str)
    {
        return;
    }
    let mut stages: Vec<String> = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    stages.push(stage.to_owned());
    let _ = std::fs::write(path, serde_json::to_vec(&stages).unwrap_or_default());
}

fn record_authoritative_preparation_stage_trace(opts: &GlobalOpts) {
    if env::var_os("TOWER_TEST_STAGE_TRACE_CHILD").is_some() {
        return;
    }
    let Some(path) = env::var_os("TOWER_TEST_PREPARATION_STAGE_TRACE") else {
        return;
    };
    if env::var_os("TOWER_TEST_WORKSPACE").as_deref()
        != opts.workspace_dir.as_deref().map(Path::as_os_str)
    {
        return;
    }
    let stages = [
        "storage_open_reload",
        "durable_reconciliation",
        "watcher_registration",
        "watcher_catch_up",
        "watcher_barrier",
        "extension_discovery",
        "capability_catch_up",
    ];
    let _ = std::fs::write(path, serde_json::to_vec(&stages).unwrap_or_default());
}

#[cfg(feature = "startup-test-hooks")]
#[derive(Debug, Default)]
struct StartupTestHooks {
    fail_initial_reconciliation_before_commit: bool,
    emit_reconciliation_metrics: bool,
}

#[cfg(feature = "startup-test-hooks")]
impl StartupTestHooks {
    fn for_workspace(workspace_root: &Path) -> Self {
        let Some(selector) = env::var_os("TOWER_TEST_WORKSPACE") else {
            return Self::default();
        };
        let Ok(selector) = Path::new(&selector).canonicalize() else {
            return Self::default();
        };
        let Ok(workspace_root) = workspace_root.canonicalize() else {
            return Self::default();
        };
        if selector != workspace_root {
            return Self::default();
        }

        Self {
            fail_initial_reconciliation_before_commit: env::var("TOWER_TEST_FAIL_RECONCILIATION")
                .is_ok_and(|value| value == "before_commit"),
            emit_reconciliation_metrics: env::var("TOWER_TEST_METRICS")
                .is_ok_and(|value| value == "1"),
        }
    }
}

struct EngineApplyEditsHost {
    // The engine owns its extension registry. Host dependencies must not close
    // an Arc cycle back to the engine (or tear it down on its own child worker).
    state: std::sync::Weak<RwLock<EngineState>>,
}

impl EngineApplyEditsHost {
    fn new(state: Arc<RwLock<EngineState>>) -> Self {
        Self {
            state: Arc::downgrade(&state),
        }
    }
    fn with_mutation_service<T>(
        &self,
        f: impl FnOnce(&mut FileMutationService<'_>) -> Result<T, DomainError>,
    ) -> Result<T, DomainError> {
        let state = self
            .state
            .upgrade()
            .ok_or_else(|| DomainError::IoError("workspace engine is stopping".to_owned()))?;
        crate::adapters::mcp::native_tools::with_mutation_service(&state, |service| Ok(f(service)))
            .map_err(|_| DomainError::IoError("workspace edit commit failed".to_owned()))?
    }
}

impl ApplyEditsHostPort for EngineApplyEditsHost {
    fn apply_batch_edits(
        &self,
        request: WorkspaceApplyEditsRequest,
    ) -> Result<WorkspaceApplyEditsResult, DomainError> {
        self.with_mutation_service(|svc| svc.apply_batch_edits(request))
    }
}

// ── SharedExtensionHost ───────────────────────────────────────────────────────

/// Adapter that bridges the watcher's [`ExtensionHostPort`] interface to the
/// [`ExtensionRegistry`] through an `Arc<RwLock<_>>`.
///
/// # Safety
///
/// The `RwLock` read guard is acquired and released within each call — no lock
/// is held across the extension delivery, so concurrent MCP reads are never
/// starved.
pub(crate) struct SharedExtensionHost(pub(crate) Arc<RwLock<ExtensionRegistry>>);

impl ExtensionHostPort for SharedExtensionHost {
    fn on_file_indexed(&self, id: crate::domain::FileId, path: &crate::domain::RelativePath) {
        let event = {
            let guard = self.0.read().unwrap_or_else(|p| p.into_inner());
            guard.prepare_file_indexed(id, path)
        };
        event.deliver();
    }

    fn on_file_changed(&self, id: crate::domain::FileId, path: &crate::domain::RelativePath) {
        let event = {
            let guard = self.0.read().unwrap_or_else(|p| p.into_inner());
            guard.prepare_file_changed(id, path)
        };
        event.deliver();
    }

    fn on_file_deleted(&self, path: &crate::domain::RelativePath) {
        let event = {
            let guard = self.0.read().unwrap_or_else(|p| p.into_inner());
            guard.prepare_file_deleted(path)
        };
        event.deliver();
    }

    fn declared_tools(&self) -> Vec<(crate::domain::ExtensionId, extension_protocol::ToolDecl)> {
        let guard = self.0.read().unwrap_or_else(|p| p.into_inner());
        guard.declared_tools()
    }

    fn invoke(
        &self,
        tool_name: &str,
        params: serde_json::Value,
        cancellation: &dyn crate::domain::CancellationSignal,
    ) -> Result<serde_json::Value, crate::domain::InvokeError> {
        let call = {
            let guard = self.0.read().unwrap_or_else(|p| p.into_inner());
            guard.prepare_invoke(tool_name)?
        };
        call.invoke(tool_name, params, cancellation)
    }

    fn invoke_extension(
        &self,
        extension_id: &crate::domain::ExtensionId,
        tool_name: &str,
        params: serde_json::Value,
        cancellation: &dyn crate::domain::CancellationSignal,
    ) -> Result<serde_json::Value, crate::domain::InvokeError> {
        let call = {
            let guard = self.0.read().unwrap_or_else(|p| p.into_inner());
            guard.prepare_invoke_extension(extension_id, tool_name)?
        };
        call.invoke(tool_name, params, cancellation)
    }

    fn extension_slot(
        &self,
        extension_id: &crate::domain::ExtensionId,
    ) -> Option<Arc<crate::domain::extension_host::ExtensionSlot>> {
        let guard = self.0.read().unwrap_or_else(|p| p.into_inner());
        guard.extension_slot(extension_id)
    }
}

// ── EngineHandle ──────────────────────────────────────────────────────────────

/// Everything the serve loop needs, with the watcher kept alive by ownership.
pub struct EngineHandle {
    pub state: Arc<RwLock<EngineState>>,
    pub ext_registry: Arc<RwLock<ExtensionRegistry>>,
    pub push_rx: Option<std::sync::mpsc::Receiver<PushEvent>>,
    pub diag_reader: Arc<dyn DiagnosticsReader>,
    /// Shared ordering boundary for native renames and filesystem events.
    pub rename_coordinator: Arc<RenameCoordinator>,
    /// Host-owned agent-memory storage and immutable startup mode.
    pub agent_memory: AgentMemoryRuntime,
    reload_coordinator: Arc<ReloadCoordinator>,
    reload_runtime_state: Arc<ReloadRuntimeState>,
    reload_candidates: Arc<DaemonReloadCandidates>,
    extension_catch_up: Arc<ExtensionCatchUpCoordinator>,
    workspace_event_use_case: Arc<dyn crate::ports::WorkspaceEventUseCase + Send + Sync>,
    _workspace_event_publisher: Arc<CommittedEventPublisher>,
    /// Kept alive: dropping the watcher stops live sync.
    pub _watcher: NotifyWatcherAdapter,
}

impl EngineHandle {
    pub fn workspace_event_use_case(
        &self,
    ) -> Arc<dyn crate::ports::WorkspaceEventUseCase + Send + Sync> {
        Arc::clone(&self.workspace_event_use_case)
    }
}

struct WorkspaceEventComposition {
    workspace_id: crate::domain::WorkspaceId,
    store: Arc<dyn crate::ports::WorkspaceEventStorePort + Send + Sync>,
    use_case: Arc<dyn crate::ports::WorkspaceEventUseCase + Send + Sync>,
    clock: Arc<dyn crate::ports::WorkspaceEventClockPort + Send + Sync>,
}

#[derive(Clone, Copy, Debug)]
enum WorkspaceEventCompositionError {
    Configuration,
    WorkspaceIdentity,
    Store,
    Publication,
}

impl std::fmt::Display for WorkspaceEventCompositionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let class = match self {
            Self::Configuration => "configuration",
            Self::WorkspaceIdentity => "workspace_identity",
            Self::Store => "store",
            Self::Publication => "publication",
        };
        write!(formatter, "workspace event composition failed: {class}")
    }
}

fn compose_workspace_events(
    workspace_root: &Path,
    config: &TowerConfig,
    storage: &SledStorageAdapter,
    publisher: &Arc<CommittedEventPublisher>,
    clock: Arc<dyn crate::ports::WorkspaceEventClockPort + Send + Sync>,
) -> Result<
    (
        WorkspaceEventComposition,
        Arc<crate::adapters::workspace_event::SledWorkspaceEventStore>,
    ),
    WorkspaceEventCompositionError,
> {
    let policy = config
        .workspace_events
        .retention_policy()
        .map_err(|_| WorkspaceEventCompositionError::Configuration)?;
    let canonical = std::fs::canonicalize(workspace_root)
        .map_err(|_| WorkspaceEventCompositionError::WorkspaceIdentity)?;
    let digest = Sha256::digest(canonical.as_os_str().as_encoded_bytes());
    let workspace_id =
        crate::domain::WorkspaceId::new(digest.iter().map(|byte| format!("{byte:02x}")).collect())
            .map_err(|_| WorkspaceEventCompositionError::WorkspaceIdentity)?;
    let concrete_store = Arc::new(
        crate::adapters::workspace_event::SledWorkspaceEventStore::new(storage.shared_database())
            .map_err(|_| WorkspaceEventCompositionError::Store)?,
    );
    let store: Arc<dyn crate::ports::WorkspaceEventStorePort + Send + Sync> =
        concrete_store.clone();
    let use_case: Arc<dyn crate::ports::WorkspaceEventUseCase + Send + Sync> =
        Arc::new(crate::ports::WorkspaceEventService::with_atomic_admission(
            concrete_store.clone(),
            Arc::clone(&clock),
            policy,
        ));
    publisher
        .configure_workspace_event_recording(
            crate::adapters::daemon::publication::WorkspaceEventRecordingContext {
                workspace_id: workspace_id.clone(),
                use_case: Arc::clone(&use_case),
            },
        )
        .map_err(|_| WorkspaceEventCompositionError::Publication)?;
    Ok((
        WorkspaceEventComposition {
            workspace_id,
            store,
            use_case,
            clock,
        },
        concrete_store,
    ))
}

#[derive(Clone, Copy, Debug)]
enum WorkspaceEventRepairError {
    Domain,
    Store,
}

impl std::fmt::Display for WorkspaceEventRepairError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let class = match self {
            Self::Domain => "domain",
            Self::Store => "store",
        };
        write!(formatter, "workspace event startup repair failed: {class}")
    }
}

fn repair_startup_events(
    store: &crate::adapters::workspace_event::SledWorkspaceEventStore,
    before: &crate::domain::WorkspaceSnapshot,
    after: &crate::domain::WorkspaceSnapshot,
    composition: &WorkspaceEventComposition,
) -> Result<(), WorkspaceEventRepairError> {
    repair_workspace_events(before, after, composition)?;
    // A durable deletion can predate both snapshots. The latest-path projection
    // survives pruning and still identifies the missing journal entry.
    let live_paths = store
        .live_paths(&composition.workspace_id)
        .map_err(|_| WorkspaceEventRepairError::Store)?;
    let current: std::collections::BTreeSet<_> =
        after.files.iter().map(|file| &file.path).collect();
    let missing = live_paths
        .into_iter()
        .filter(|path| !current.contains(path))
        .map(|path| crate::adapters::daemon::publication::CommittedFileEvent::Deleted { path })
        .collect::<Vec<_>>();
    record_startup_changes(before, after, composition, &missing)
}

fn repair_workspace_events(
    before: &crate::domain::WorkspaceSnapshot,
    after: &crate::domain::WorkspaceSnapshot,
    composition: &WorkspaceEventComposition,
) -> Result<(), WorkspaceEventRepairError> {
    use crate::adapters::daemon::publication::CommittedFileEvent;
    use crate::domain::EventKind;

    let mut changes = Vec::new();
    for file in &after.files {
        let latest = composition
            .store
            .latest_path_state(&composition.workspace_id, &file.path)
            .map_err(|_| WorkspaceEventRepairError::Store)?;
        let change = match latest {
            Some(latest) if latest.kind != EventKind::Deleted => {
                if latest.version.is_some() && latest.version == file.content_hash {
                    continue;
                }
                CommittedFileEvent::Changed {
                    file_id: file.id,
                    path: file.path.clone(),
                }
            }
            _ => CommittedFileEvent::Indexed {
                file_id: file.id,
                path: file.path.clone(),
            },
        };
        changes.push(change);
    }
    for file in &before.files {
        if after.files.iter().any(|current| current.path == file.path) {
            continue;
        }
        let latest = composition
            .store
            .latest_path_state(&composition.workspace_id, &file.path)
            .map_err(|_| WorkspaceEventRepairError::Store)?;
        if latest.is_some_and(|latest| latest.kind == EventKind::Deleted) {
            continue;
        }
        changes.push(CommittedFileEvent::Deleted {
            path: file.path.clone(),
        });
    }
    record_startup_changes(before, after, composition, &changes)
}

fn record_startup_changes(
    before: &crate::domain::WorkspaceSnapshot,
    after: &crate::domain::WorkspaceSnapshot,
    composition: &WorkspaceEventComposition,
    changes: &[crate::adapters::daemon::publication::CommittedFileEvent],
) -> Result<(), WorkspaceEventRepairError> {
    let drafts = crate::adapters::daemon::publication::snapshot_changes_to_workspace_event_drafts(
        before,
        after,
        changes,
        crate::domain::EventOrigin::StartupReconciliation,
        composition.clock.now_utc(),
    )
    .map_err(|_| WorkspaceEventRepairError::Domain)?;
    for draft in drafts {
        composition
            .use_case
            .record(&composition.workspace_id, draft)
            .map_err(|_| WorkspaceEventRepairError::Store)?;
    }
    Ok(())
}

fn open_storage(
    workspace_root: &Path,
) -> Result<(SledStorageAdapter, ProjectWorkspace, InvertedIndex), String> {
    let db_path = workspace_root.join(".tower").join("db");
    std::fs::create_dir_all(&db_path)
        .map_err(|_| "workspace storage directory creation failed: io".to_owned())?;

    SledStorageAdapter::open(&db_path)
        .map_err(|_| "workspace storage open failed: storage".to_owned())
}

struct WorkspaceLoadResult {
    workspace: ProjectWorkspace,
    index: InvertedIndex,
    reconciliation: ReconciliationReport,
}

#[derive(Debug)]
enum WorkspaceLoadError {
    Reconciliation(ScanError),
    Watcher {
        operation: &'static str,
        source: WatcherError,
    },
}

impl WorkspaceLoadError {
    fn operation(&self) -> &'static str {
        match self {
            Self::Reconciliation(ScanError::MarkerRead { .. }) => "marker_read",
            Self::Reconciliation(ScanError::Enumeration { .. }) => "enumeration",
            Self::Reconciliation(ScanError::Metadata { .. }) => "metadata_read",
            Self::Reconciliation(ScanError::ContentRead { .. }) => "content_read",
            Self::Reconciliation(ScanError::Persistence { operation, .. }) => operation,
            Self::Watcher { operation, .. } => operation,
        }
    }

    fn redacted_reason(&self) -> &'static str {
        match self {
            Self::Reconciliation(ScanError::MarkerRead { .. }) => "scan marker read failed",
            Self::Reconciliation(ScanError::Enumeration { .. }) => "workspace enumeration failed",
            Self::Reconciliation(ScanError::Metadata { .. }) => "file metadata read failed",
            Self::Reconciliation(ScanError::ContentRead { .. }) => "file content read failed",
            Self::Reconciliation(ScanError::Persistence { .. }) => {
                "reconciliation persistence failed"
            }
            Self::Watcher {
                source: WatcherError::ChannelClosed,
                ..
            } => "watcher channel closed",
            Self::Watcher {
                source: WatcherError::NotifyInit(_),
                ..
            } => "watcher initialization failed",
            Self::Watcher {
                source: WatcherError::NotifyWatch(_),
                ..
            } => "watcher registration failed",
            Self::Watcher {
                source: WatcherError::Storage(_),
                ..
            } => "watcher storage operation failed",
            Self::Watcher {
                source: WatcherError::SpawnFailed(_),
                ..
            } => "watcher worker startup failed",
        }
    }
}

impl std::fmt::Display for WorkspaceLoadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "tower: workspace reconciliation failed during {}",
            self.operation()
        )?;
        write!(formatter, ": {}", self.redacted_reason())
    }
}

impl std::error::Error for WorkspaceLoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Reconciliation(source) => Some(source),
            Self::Watcher { source, .. } => Some(source),
        }
    }
}

fn load_workspace_index(
    workspace_root: &Path,
    storage: &mut SledStorageAdapter,
    workspace: ProjectWorkspace,
    index: InvertedIndex,
    cancelled: Option<&AtomicBool>,
    #[cfg(feature = "startup-test-hooks")] hooks: &StartupTestHooks,
) -> Result<WorkspaceLoadResult, WorkspaceLoadError> {
    let mut workspace = workspace;
    let mut index = index;
    let never_cancelled = AtomicBool::new(false);
    let cancelled = cancelled.unwrap_or(&never_cancelled);
    #[cfg(not(feature = "startup-test-hooks"))]
    let reconciliation = crate::adapters::fs::scan::reconcile_workspace_cancellable(
        workspace_root,
        storage,
        &mut workspace,
        &mut index,
        cancelled,
        || Ok(()),
    );
    #[cfg(feature = "startup-test-hooks")]
    let reconciliation = crate::adapters::fs::scan::reconcile_workspace_cancellable(
        workspace_root,
        storage,
        &mut workspace,
        &mut index,
        cancelled,
        || {
            if hooks.fail_initial_reconciliation_before_commit {
                Err(ScanError::Persistence {
                    operation: "apply_reconciliation_delta",
                    source: PortError::ReconciliationFailed {
                        operation: "apply_reconciliation_delta",
                        reason: "injected startup reconciliation failure".to_owned(),
                    },
                })
            } else {
                Ok(())
            }
        },
    );
    let reconciliation = reconciliation.map_err(WorkspaceLoadError::Reconciliation)?;
    Ok(WorkspaceLoadResult {
        workspace,
        index,
        reconciliation,
    })
}

fn ast_index_for_workspace(workspace_root: &Path) -> Arc<dyn AstIndexPort + Send + Sync> {
    let ast_base_dir = match global_ast_workspace_dir() {
        Some(_) => workspace_ast_dir(&compute_workspace_key(workspace_root)),
        None => {
            let _ = writeln!(
                std::io::stderr(),
                "tower: warning — XDG data directory unavailable; \
                 AST index will be stored in <workspace>/.tower/ast"
            );
            workspace_root.join(".tower").join("ast")
        }
    };
    Arc::new(XdgAstIndexAdapter::new(ast_base_dir))
}

fn format_queue_for_workspace(
    workspace_root: &Path,
    tower_config: &TowerConfig,
) -> (SharedFormatQueue, FormatterEchoSet) {
    let format_queue: SharedFormatQueue = Arc::new(crate::adapters::formatter::FormatQueue::new(
        tower_config.formatter.clone(),
        workspace_root.to_path_buf(),
    ));
    let echo_set = format_queue
        .shared_echo_set()
        .unwrap_or_else(|| Arc::new(Mutex::new(HashMap::new())));
    (format_queue, echo_set)
}

#[allow(clippy::too_many_arguments)] // Composition boundary: existing resources plus cancellation.
fn load_extension_registry(
    opts: &GlobalOpts,
    workspace_root: &Path,
    tower_config: &TowerConfig,
    state: &Arc<RwLock<EngineState>>,
    ext_registry: &Arc<RwLock<ExtensionRegistry>>,
    ext_ast_index: Arc<dyn AstIndexPort + Send + Sync>,
    format_queue: Arc<dyn crate::adapters::formatter::FormatQueuePort + Send + Sync>,
    agent_memory_storage: Arc<dyn AgentMemoryStoragePort>,
    reload_candidates: &Arc<DaemonReloadCandidates>,
    extension_catch_up: &Arc<ExtensionCatchUpCoordinator>,
    cancelled: Option<&AtomicBool>,
) -> Result<mpsc::Receiver<PushEvent>, String> {
    let (push_tx, push_rx) = mpsc::channel::<PushEvent>();
    let ext_dir_arg = resolve_extensions_dir_arg(opts);
    let env_extension_dir = env::var("TOWER_EXTENSIONS_DIR").ok();
    let extension_dirs = resolve_extension_dirs(
        ext_dir_arg.as_deref(),
        env_extension_dir.as_deref(),
        global_extensions_dir(),
        workspace_root,
    );

    let ext_fs: Arc<dyn crate::adapters::extension::host_deps::FsAdapter + Send + Sync> =
        Arc::new(Mutex::new(RealFs::new(workspace_root)));

    let ext_deps = ExtensionHostDeps {
        fs: ext_fs,
        ast_index: ext_ast_index as Arc<dyn AstIndexPort>,
        format_queue: format_queue as Arc<dyn crate::adapters::formatter::FormatQueuePort>,
        apply_edits: Arc::new(EngineApplyEditsHost::new(Arc::clone(state))),
        push_tx: Some(push_tx),
        agent_memory_storage: Some(agent_memory_storage),
        agent_memory_namespace: None,
    };

    let init_configs = extension_init_configs(tower_config).map_err(|error| error.to_string())?;

    let publication = state
        .read()
        .map_err(|_| "engine state lock poisoned")?
        .publication
        .clone();
    let lint_request_timeout = tower_config
        .lint_request_timeout()
        .map_err(|error| error.to_string())?;
    let request_timeouts = ExtensionRequestTimeouts::with_lint(
        tower_config.extensions.request_timeout(),
        lint_request_timeout,
    );
    let start_ordered =
        |publisher: &Arc<CommittedEventPublisher>,
         extension_id: &ExtensionId,
         instance: Box<dyn crate::domain::extension_host::ExtensionInstance>| {
            let _commit = publisher.commit_lock();
            let snapshot = state
                .read()
                .unwrap_or_else(|poison| poison.into_inner())
                .workspace_arc()
                .read()
                .unwrap_or_else(|poison| poison.into_inner())
                .snapshot()
                .files
                .into_iter()
                .map(|file| SnapshotEntry {
                    file_id: file.id,
                    path: file.path,
                })
                .collect();
            let preparing = extension_dependency_bindings(tower_config).contains_key(extension_id);
            let (instance, delivery) = super::delivery::OrderedExtension::spawn_with_catch_up(
                instance,
                Arc::clone(publisher),
                snapshot,
                preparing,
                Arc::clone(extension_catch_up),
            )
            .map_err(|_| "extension delivery worker failed".to_owned())?;

            let subscribed = publisher.subscribe(extension_id.clone(), delivery);
            // Rejected registration joins a worker which needs the publication gate.
            drop(_commit);
            subscribed.map_err(|_| "duplicate or closed extension epoch".to_owned())?;
            Ok::<_, String>(instance)
        };
    let mut pending = Vec::new();
    let mut delivery_error = None;
    let mut registration_error = None;
    let sources = crate::adapters::extension::discovery::load_extensions_with_register_cancellable_with_timeouts(
        &extension_dirs,
        linked_roots_for_extension_discovery(
            ext_dir_arg.as_deref(),
            env_extension_dir.as_deref(),
            &tower_config.extensions.linked,
        ),
        ext_deps.clone(),
        request_timeouts,
        &tower_config.extensions.disabled,
        &init_configs,
        cancelled,
        |instance, name, _| {
            let extension_id = ExtensionId::new(name);
            let discovered_build_id = instance.discovered_build_id().cloned();
            if publication.is_none() {
                let manifest = instance.manifest().clone();
                let build_id = discovered_build_id
                    .unwrap_or_else(|| unavailable_extension_build_id(&manifest));
                let generation = ExtensionGeneration::new(
                    instance,
                    build_id,
                    ExtensionProcessGeneration::new(1),
                );
                if ext_registry
                    .write()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .register_generation(generation)
                    .is_err()
                {
                    registration_error = Some("duplicate extension identity".to_owned());
                }
                return;
            }
            let requires_pinning =
                instance.manifest().reload == extension_protocol::ReloadPolicy::Stateless;
            if requires_pinning {
                pending.push((extension_id, instance, false, discovered_build_id));
                return;
            }
            let publisher = publication.as_ref().expect("publication was checked");
match start_ordered(publisher,&extension_id,instance) {
Ok(instance)=>pending.push((extension_id,instance,true,discovered_build_id)),
Err(error)=>delivery_error=Some(error),
}
        },
    );
    if let Some(error) = delivery_error {
        return Err(error);
    }
    if let Some(error) = registration_error {
        return Err(error);
    }
    let sources = Arc::new(sources);
    let mut generations = Vec::with_capacity(pending.len());
    for (extension_id, mut instance, ordered, discovered_build_id) in pending {
        let manifest = instance.manifest().clone();
        let (instance, build_id, activation): (
            Box<dyn crate::domain::extension_host::ExtensionInstance>,
            _,
            Option<SupervisorActivation>,
        ) = if manifest.reload == extension_protocol::ReloadPolicy::Stateless {
            instance.shutdown();
            let (pinned_manifest, pinned) = sources
                .reload_source(&extension_id, &workspace_root.join(".tower/reload"))
                .map_err(|_| format!("failed to pin extension build: {}", extension_id.as_str()))?;
            let build_id = pinned.build_id().clone();
            let scoped_deps = crate::adapters::extension::discovery::prepare_reload_manifest_deps(
                &ext_deps,
                &pinned_manifest,
            )
            .map_err(|_| {
                format!(
                    "failed to prepare extension capabilities: {}",
                    extension_id.as_str()
                )
            })?;
            let init_config = init_configs.get(extension_id.as_str()).cloned();
            let timeout = request_timeouts.for_extension(extension_id.as_str());
            let supervisor = match pinned_manifest.activation {
                extension_protocol::Activation::Eager => ExtensionSupervisor::new_pinned_active(
                    pinned_manifest,
                    scoped_deps,
                    timeout,
                    init_config,
                    pinned,
                )
                .map_err(|_| {
                    format!(
                        "failed to start pinned extension: {}",
                        extension_id.as_str()
                    )
                })?,
                extension_protocol::Activation::Lazy => ExtensionSupervisor::new_pinned(
                    pinned_manifest,
                    scoped_deps,
                    timeout,
                    init_config,
                    pinned,
                ),
            };
            let activation =
                supervisor.reload_activation(build_id.clone(), ExtensionProcessGeneration::new(1));
            (Box::new(supervisor), build_id, Some(activation))
        } else {
            let build_id =
                discovered_build_id.unwrap_or_else(|| unavailable_extension_build_id(&manifest));
            (instance, build_id, None)
        };
        let instance = if ordered {
            instance
        } else if let Some(publisher) = &publication {
            start_ordered(publisher, &extension_id, instance)?
        } else {
            instance
        };
        let mut generation =
            ExtensionGeneration::new(instance, build_id, ExtensionProcessGeneration::new(1));
        if let Some(activation) = activation {
            generation = generation.with_activation(activation);
        }
        generations.push(generation);
    }
    {
        let mut registry = ext_registry
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        for generation in generations {
            registry
                .register_generation(generation)
                .map_err(|_| "duplicate extension identity".to_owned())?;
        }
    }
    reload_candidates.install(Arc::new(SidecarReloadCandidateAdapter::new(
        sources,
        workspace_root.join(".tower/reload"),
        ext_deps.clone(),
        tower_config.extensions.request_timeout(),
        None,
    )));

    register_bundled_debug_extension(
        ext_registry,
        ext_deps,
        tower_config.extensions.request_timeout(),
        tower_config,
    )?;
    let ext_tool_count = ext_registry
        .read()
        .unwrap_or_else(|poison| poison.into_inner())
        .declared_tools()
        .len();
    if ext_tool_count > 0 {
        let _ = writeln!(
            std::io::stderr(),
            "tower: loaded {ext_tool_count} extension tool(s)"
        );
    }
    Ok(push_rx)
}

fn unavailable_extension_build_id(manifest: &ExtensionManifest) -> ExtensionBuildId {
    let mut digest = Sha256::new();
    digest.update(b"tower-unavailable-extension-build\0");
    digest.update(manifest.name.as_bytes());
    digest.update([0]);
    digest.update(manifest.version.as_bytes());
    for argument in &manifest.command {
        digest.update([0]);
        digest.update(argument.as_bytes());
    }
    ExtensionBuildId::from_digest(digest.finalize().into())
}

/// Explicit extension directories replace every default discovery source,
/// including configured linked package roots.
pub(crate) fn linked_roots_for_extension_discovery<'a>(
    cli_arg: Option<&str>,
    env_var: Option<&str>,
    configured_links: &'a [std::path::PathBuf],
) -> &'a [std::path::PathBuf] {
    if cli_arg.is_some_and(|value| !value.is_empty())
        || env_var.is_some_and(|value| !value.is_empty())
    {
        &[]
    } else {
        configured_links
    }
}

fn extension_init_configs(
    tower_config: &TowerConfig,
) -> Result<ExtensionInitConfigMap, crate::adapters::config::ConfigError> {
    let mut init_configs: ExtensionInitConfigMap = tower_config
        .extensions
        .initialize
        .iter()
        .map(|(identity, config)| (identity.clone(), serde_json::Value::Object(config.clone())))
        .collect();
    let lsp_disabled = tower_config
        .extensions
        .disabled
        .iter()
        .any(|name| name == "lsp");
    if tower_config.lsp_budget_required() {
        let diagnostics_timeout = tower_config.extensions.lsp_diagnostics_timeout()?;
        init_configs.insert(
            "lsp".to_owned(),
            lsp_initialize_payload_with_diagnostics_timeout(&tower_config.lsp, diagnostics_timeout),
        );
    } else if !lsp_disabled {
        init_configs.insert(
            "lsp".to_owned(),
            lsp_initialize_payload_with_diagnostics_timeout(&tower_config.lsp, None),
        );
    }
    if let Some(debug_config) = tower_config.debug.for_extension_initialize() {
        init_configs.insert("debug".to_owned(), debug_config);
    }
    let semantic = &tower_config.semantic_context;
    let mut embedding = serde_json::Map::new();
    embedding.insert(
        "provider".to_owned(),
        semantic.embedding.provider.clone().into(),
    );
    embedding.insert(
        "base_url".to_owned(),
        semantic.embedding.base_url.clone().into(),
    );
    embedding.insert("model".to_owned(), semantic.embedding.model.clone().into());
    embedding.insert(
        "timeout_ms".to_owned(),
        semantic.embedding.timeout_ms.into(),
    );
    embedding.insert(
        "batch_size".to_owned(),
        semantic.embedding.batch_size.into(),
    );
    if let Some(dimensions) = semantic.embedding.dimensions {
        embedding.insert("dimensions".to_owned(), dimensions.into());
    }
    embedding.insert(
        "allow_remote".to_owned(),
        semantic.embedding.allow_remote.into(),
    );
    if let Some(api_key_env) = &semantic.embedding.api_key_env {
        embedding.insert("api_key_env".to_owned(), api_key_env.clone().into());
    }
    let mut timeouts = serde_json::Map::new();
    timeouts.insert("search_ms".to_owned(), semantic.timeouts.search_ms.into());
    if let Some(reindex_ms) = semantic.timeouts.reindex_ms {
        timeouts.insert("reindex_ms".to_owned(), reindex_ms.into());
    }
    init_configs.insert(
        "semantic_context".to_owned(),
        serde_json::Value::Object(serde_json::Map::from_iter([
            ("enabled".to_owned(), semantic.enabled.into()),
            ("embedding".to_owned(), embedding.into()),
            ("timeouts".to_owned(), timeouts.into()),
            (
                "chunking".to_owned(),
                serde_json::json!({
                    "target_bytes": semantic.chunking.target_bytes,
                    "overlap_bytes": semantic.chunking.overlap_bytes,
                    "max_file_bytes": semantic.chunking.max_file_bytes,
                }),
            ),
            (
                "store".to_owned(),
                serde_json::json!({
                    "backend": semantic.store.backend,
                    "path": ".tower/semantic_context/index.sqlite3",
                }),
            ),
        ])),
    );
    Ok(init_configs)
}

fn register_bundled_debug_extension(
    ext_registry: &Arc<RwLock<ExtensionRegistry>>,
    ext_deps: ExtensionHostDeps,
    request_timeout: Option<std::time::Duration>,
    tower_config: &TowerConfig,
) -> Result<(), String> {
    if tower_config.debug.is_empty()
        || tower_config
            .extensions
            .disabled
            .iter()
            .any(|name| name == "debug")
    {
        return Ok(());
    }

    let mut manifest: ExtensionManifest = match toml::from_str(BUNDLED_DEBUG_MANIFEST) {
        Ok(manifest) => manifest,
        Err(err) => {
            return Err(format!("invalid bundled debug extension manifest: {err}"));
        }
    };

    if let Some(command) = debug_extension_binary_path()
        && let Some(argv0) = manifest.command.first_mut()
    {
        *argv0 = command;
    }

    let instance = Box::new(ExtensionSupervisor::new(
        manifest,
        ext_deps,
        request_timeout,
        tower_config.debug.for_extension_initialize(),
    ));
    let mut guard = ext_registry
        .write()
        .unwrap_or_else(|poison| poison.into_inner());
    match guard.register(instance) {
        Ok(()) | Err(RegistrationError::DuplicateName(_)) => Ok(()),
    }
}

fn debug_extension_binary_path() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    // In-process integration tests run from Cargo's private build directory.
    // Cargo exposes the actual host binary, beside the prebuilt sidecar.
    #[cfg(feature = "testing")]
    let exe = std::env::var_os("CARGO_BIN_EXE_tower")
        .map(std::path::PathBuf::from)
        .unwrap_or(exe);
    let exe_dir = exe.parent()?;
    let bin_dir = if exe_dir.file_name().is_some_and(|name| name == "deps") {
        exe_dir.parent()?
    } else {
        exe_dir
    };
    let bin = bin_dir.join(format!("debug_extension{}", std::env::consts::EXE_SUFFIX));
    bin.exists().then(|| bin.to_string_lossy().into_owned())
}

fn inject_extension_host(
    state: &Arc<RwLock<EngineState>>,
    ext_registry: &Arc<RwLock<ExtensionRegistry>>,
) -> Result<(), String> {
    let host: Arc<dyn ExtensionHostPort + Send + Sync> =
        Arc::new(SharedExtensionHost(Arc::clone(ext_registry)));
    state
        .write()
        .map_err(|_| "engine state lock poisoned".to_string())?
        .set_plugin_host(host);
    Ok(())
}

fn start_watcher(
    workspace_root: &Path,
    state: &Arc<RwLock<EngineState>>,
    storage_for_watcher: SledStorageAdapter,
    ext_registry: &Arc<RwLock<ExtensionRegistry>>,
    echo_set: FormatterEchoSet,
    rename_coordinator: Arc<RenameCoordinator>,
    cancelled: Option<Arc<AtomicBool>>,
) -> Result<NotifyWatcherAdapter, WatcherError> {
    let watcher_workspace = state
        .read()
        .unwrap_or_else(|poison| poison.into_inner())
        .workspace_arc();
    let watcher_index = state
        .read()
        .unwrap_or_else(|poison| poison.into_inner())
        .index_arc();
    let watcher_ext_host: Box<dyn ExtensionHostPort + Send + Sync> =
        Box::new(SharedExtensionHost(Arc::clone(ext_registry)));
    let doc_sync: Arc<dyn crate::ports::DocumentSyncPort + Send + Sync> =
        Arc::new(NoOpDocumentSync);

    let publication = state
        .read()
        .map_err(|_| WatcherError::ChannelClosed)?
        .publication
        .clone();
    let watcher = NotifyWatcherAdapter::with_publication(
        workspace_root.to_path_buf(),
        watcher_workspace,
        watcher_index,
        Box::new(storage_for_watcher),
        watcher_ext_host,
        doc_sync,
        echo_set,
        rename_coordinator,
        cancelled.unwrap_or_else(|| Arc::new(AtomicBool::new(false))),
        publication,
    )?;

    let _ = writeln!(std::io::stderr(), "tower: filesystem watcher active");
    Ok(watcher)
}

fn replay_initial_index_to_extensions(
    state: &Arc<RwLock<EngineState>>,
    ext_registry: &Arc<RwLock<ExtensionRegistry>>,
) -> Result<(), String> {
    let replay: Vec<(crate::domain::FileId, crate::domain::RelativePath)> = {
        let ws_arc = state
            .read()
            .map_err(|_| "engine state lock poisoned".to_string())?
            .workspace_arc();
        let ws = ws_arc.read().unwrap_or_else(|p| p.into_inner());
        ws.all_file_ids()
            .into_iter()
            .filter_map(|id| ws.get(id).ok().map(|vf| (id, vf.path.clone())))
            .collect()
    };
    if replay.is_empty() {
        return Ok(());
    }

    let _ = writeln!(
        std::io::stderr(),
        "tower: delivering {} indexed file(s) to extensions",
        replay.len()
    );
    let host = SharedExtensionHost(Arc::clone(ext_registry));
    for (id, path) in replay {
        host.on_file_indexed(id, &path);
    }
    Ok(())
}

// ── build_engine ──────────────────────────────────────────────────────────────

/// Assemble the engine from a workspace root and a loaded config.
///
/// Opens Sled, runs the initial workspace scan (or reconcile if already done),
/// builds shared state, loads sidecar extensions, and starts the filesystem
/// watcher. Serving (stdio or socket) is the caller's responsibility.
///
/// The `tower_config` is passed in ready-to-use; callers are responsible for
/// loading it via `config::load` before calling this function.
pub fn build_engine(opts: &GlobalOpts, tower_config: TowerConfig) -> Result<EngineHandle, String> {
    build_engine_with_clock(
        opts,
        tower_config,
        Arc::new(crate::adapters::workspace_event::SystemClock::new()),
    )
}

fn build_engine_with_clock(
    opts: &GlobalOpts,
    mut tower_config: TowerConfig,
    clock: Arc<dyn crate::ports::WorkspaceEventClockPort + Send + Sync>,
) -> Result<EngineHandle, String> {
    let workspace_root = resolve_workspace_root(opts);
    let (agent_memory_storage, agent_memory_init) =
        host_memory_configuration(&workspace_root, &tower_config.agent_memory)
            .map_err(|error| error.to_string())?;
    let agent_memory = AgentMemoryRuntime::new(agent_memory_storage, agent_memory_init.clone());
    install_agent_memory_init(&mut tower_config, &agent_memory_init)?;
    if tower_config.lsp_budget_required() {
        tower_config
            .extensions
            .lsp_diagnostics_timeout()
            .map_err(|error| error.to_string())?;
    }
    #[cfg(feature = "startup-test-hooks")]
    let startup_test_hooks = StartupTestHooks::for_workspace(&workspace_root);
    emit_lsp_startup_diagnostics(&tower_config, &workspace_root);
    let (mut storage, workspace, index) = open_storage(&workspace_root)?;
    record_preparation_stage_trace(opts, "storage_open_reload");
    let publisher = Arc::new(CommittedEventPublisher::new(0));
    let (workspace_events, event_store) =
        compose_workspace_events(&workspace_root, &tower_config, &storage, &publisher, clock)
            .map_err(|error| error.to_string())?;
    let workspace_before_reconciliation = workspace.snapshot();
    #[cfg(feature = "startup-test-hooks")]
    let rewrite_counter = storage.reconciliation_rewrite_counter();
    #[cfg(feature = "startup-test-hooks")]
    let rewrite_count_before_prepare = rewrite_counter.snapshot();
    let ext_ast_index = ast_index_for_workspace(&workspace_root);
    let (format_queue, echo_set) = format_queue_for_workspace(&workspace_root, &tower_config);
    let ext_registry = Arc::new(RwLock::new(ExtensionRegistry::new()));
    let prepare = || -> Result<_, String> {
        let WorkspaceLoadResult {
            workspace,
            index,
            reconciliation,
        } = load_workspace_index(
            &workspace_root,
            &mut storage,
            workspace,
            index,
            None,
            #[cfg(feature = "startup-test-hooks")]
            &startup_test_hooks,
        )
        .map_err(|error| error.to_string())?;
        repair_startup_events(
            &event_store,
            &workspace_before_reconciliation,
            &workspace.snapshot(),
            &workspace_events,
        )
        .map_err(|error| error.to_string())?;
        record_preparation_stage_trace(opts, "workspace_event_repair");
        let _ = writeln!(
            std::io::stderr(),
            "tower: reconciled index — {} added, {} removed, {} unchanged",
            reconciliation.added,
            reconciliation.removed,
            reconciliation.unchanged
        );
        let storage_for_watcher = storage.try_clone();
        let mut engine_state = EngineState::new_with_workspace_events(
            workspace,
            index,
            Box::new(storage),
            Box::new(RealFs::new(&workspace_root)),
            Arc::clone(&workspace_events.use_case),
        );
        engine_state.publication = Some(Arc::clone(&publisher));
        let state = Arc::new(RwLock::new(engine_state));
        inject_extension_host(&state, &ext_registry)?;
        let rename_coordinator = Arc::new(RenameCoordinator::default());
        let watcher = start_watcher(
            &workspace_root,
            &state,
            storage_for_watcher,
            &ext_registry,
            echo_set,
            Arc::clone(&rename_coordinator),
            None,
        )
        .map_err(|source| WorkspaceLoadError::Watcher {
            operation: "watcher_registration",
            source,
        })
        .map_err(|error| error.to_string())?;
        record_preparation_stage_trace(opts, "watcher_registration");
        watcher
            .request_catch_up()
            .map_err(|source| WorkspaceLoadError::Watcher {
                operation: "watcher_catch_up",
                source,
            })
            .map_err(|error| error.to_string())?;
        record_preparation_stage_trace(opts, "watcher_catch_up");
        watcher
            .barrier()
            .map_err(|source| WorkspaceLoadError::Watcher {
                operation: "watcher_barrier",
                source,
            })
            .map_err(|error| error.to_string())?;
        record_preparation_stage_trace(opts, "watcher_barrier");
        {
            let mut engine = state
                .write()
                .map_err(|_| "engine state lock poisoned".to_owned())?;
            engine.configure_workspace_event_commit(Arc::clone(&publisher));
            engine.publication = None;
        }
        Ok((state, watcher, rename_coordinator))
    };
    #[cfg(feature = "startup-test-hooks")]
    let (prepared, mut reconciliation_metrics) = collect_reconciliation_metrics(prepare);
    #[cfg(not(feature = "startup-test-hooks"))]
    let prepared = prepare();
    let (state, _watcher, rename_coordinator) = prepared?;
    let reload_runtime_state = Arc::new(ReloadRuntimeState::new());
    let reload_coordinator = Arc::new(
        ReloadCoordinator::unavailable()
            .with_registration(Arc::clone(&reload_runtime_state) as Arc<dyn ReloadRegistration>),
    );
    let reload_candidates = Arc::new(DaemonReloadCandidates::default());
    let extension_catch_up = Arc::new(ExtensionCatchUpCoordinator::new(
        Arc::new(CommittedEventPublisher::new(0)),
        Arc::new(extension_dependency_policy(&tower_config)),
    ));
    #[cfg(feature = "startup-test-hooks")]
    if startup_test_hooks.emit_reconciliation_metrics {
        reconciliation_metrics = with_storage_rewrite_delta(
            reconciliation_metrics,
            rewrite_count_before_prepare,
            rewrite_counter.snapshot(),
        );
        emit_reconciliation_metrics(reconciliation_metrics);
    }
    record_preparation_stage_trace(opts, "extension_discovery");
    let push_rx = load_extension_registry(
        opts,
        &workspace_root,
        &tower_config,
        &state,
        &ext_registry,
        ext_ast_index,
        format_queue,
        agent_memory.storage(),
        &reload_candidates,
        &extension_catch_up,
        None,
    )?;
    replay_initial_index_to_extensions(&state, &ext_registry)?;
    let diag_reader: Arc<dyn DiagnosticsReader> = Arc::new(NoOpDiagnosticsReader);

    Ok(EngineHandle {
        state,
        ext_registry,
        push_rx: Some(push_rx),
        diag_reader,
        rename_coordinator,
        agent_memory,
        reload_coordinator,
        reload_runtime_state,
        reload_candidates,
        extension_catch_up,
        workspace_event_use_case: Arc::clone(&workspace_events.use_case),
        _workspace_event_publisher: publisher,
        _watcher,
    })
}

#[cfg(any(test, feature = "testing"))]
pub fn build_engine_with_event_clock(
    opts: &GlobalOpts,
    tower_config: TowerConfig,
    clock: Arc<dyn crate::ports::WorkspaceEventClockPort + Send + Sync>,
) -> Result<EngineHandle, String> {
    build_engine_with_clock(opts, tower_config, clock)
}

fn emit_lsp_startup_diagnostics(tower_config: &TowerConfig, workspace_root: &Path) {
    for outcome in validate_lsp_commands(
        &tower_config.lsp,
        workspace_root,
        std::env::var_os("PATH").as_deref(),
    ) {
        let diagnostic = serde_json::json!({ "outcome": outcome });
        let _ = writeln!(
            std::io::stderr(),
            "tower: LSP startup diagnostic {diagnostic}"
        );
    }
}

#[cfg(any(test, feature = "startup-test-hooks"))]
fn with_storage_rewrite_delta(
    mut metrics: ReconciliationMetrics,
    before: usize,
    after: usize,
) -> ReconciliationMetrics {
    metrics.file_record_rewrites += after.saturating_sub(before);
    metrics
}

#[cfg(feature = "startup-test-hooks")]
fn emit_reconciliation_metrics(metrics: ReconciliationMetrics) {
    let _ = writeln!(
        std::io::stderr(),
        "tower: reconciliation-metrics {{\"content_reads\":{},\"content_hashes\":{},\"file_record_rewrites\":{}}}",
        metrics.content_reads,
        metrics.content_hashes,
        metrics.file_record_rewrites
    );
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::{Arc, Barrier, Mutex, mpsc};
    use std::time::Duration;

    use super::*;
    use crate::adapters::config::{LspConfig, LspServerConfig, load};
    use crate::adapters::daemon::socket::WorkspaceDaemonOwner;
    use crate::adapters::extension::host_deps::{HostDeps, UnsupportedApplyEditsHost};
    use crate::adapters::formatter::NoOpFormatQueue;
    use crate::adapters::{InMemoryAstIndex, InMemoryFs};
    use crate::domain::{ReplayOutcome, SubscriberId, Timestamp, WorkspaceId};
    use crate::ports::{WorkspaceEventClockPort, WorkspaceEventStorePort};
    use tempfile::TempDir;

    #[derive(Debug)]
    struct FixedWorkspaceEventClock(Timestamp);

    impl WorkspaceEventClockPort for FixedWorkspaceEventClock {
        fn now_utc(&self) -> Timestamp {
            self.0
        }
    }

    fn event_test_options(workspace: &TempDir) -> GlobalOpts {
        let extensions = workspace.path().join("extensions");
        std::fs::create_dir_all(&extensions).expect("create empty extension directory");
        GlobalOpts {
            workspace_dir: Some(workspace.path().to_path_buf()),
            extensions_dir: Some(extensions),
        }
    }

    fn event_test_config(max_retained_events: u64) -> TowerConfig {
        toml::from_str(&format!(
            "[workspace_events]\nmax_retained_events = {max_retained_events}\nmax_subscribers = 7\nsubscriber_inactivity_secs = 900\n"
        ))
        .expect("parse non-default workspace event policy")
    }

    fn workspace_id_for(root: &Path) -> WorkspaceId {
        let canonical = std::fs::canonicalize(root).expect("canonicalize workspace");
        let digest = Sha256::digest(canonical.as_os_str().as_encoded_bytes());
        WorkspaceId::new(digest.iter().map(|byte| format!("{byte:02x}")).collect()).unwrap()
    }

    fn replay_all(
        use_case: &dyn crate::ports::WorkspaceEventUseCase,
        workspace_id: &WorkspaceId,
        subscriber: &str,
    ) -> Vec<crate::domain::WorkspaceEvent> {
        let subscriber = SubscriberId::new(subscriber.to_owned()).unwrap();
        use_case
            .register_subscriber(workspace_id, subscriber.clone(), None)
            .expect("register subscriber");
        match use_case
            .replay(workspace_id, &subscriber, None, 100)
            .expect("replay workspace events")
        {
            ReplayOutcome::Page(page) => page.events,
            ReplayOutcome::Gap(gap) => match use_case
                .replay_from_recovery(workspace_id, &subscriber, gap.recovery_cursor, 100)
                .expect("recover retained workspace events")
            {
                ReplayOutcome::Page(page) => page.events,
                ReplayOutcome::Gap(_) => panic!("recovery cursor must remain available"),
            },
        }
    }

    #[test]
    fn startup_repair_precedes_extension_discovery_and_watcher_activation() {
        if std::env::var_os("TOWER_TEST_STAGE_TRACE_CHILD").is_some() {
            let workspace = std::env::var_os("TOWER_TEST_WORKSPACE")
                .map(PathBuf::from)
                .expect("stage trace child workspace");
            let opts = GlobalOpts {
                workspace_dir: Some(workspace),
                extensions_dir: None,
            };
            // Exercise the normal root and the prepared-startup root. Stage
            // markers are emitted by their real operations, never by this child.
            let engine =
                build_engine(&opts, event_test_config(17)).expect("build normal composition root");
            drop(engine);
            let owner = WorkspaceDaemonOwner::acquire(
                opts.workspace_dir.as_deref().expect("child workspace root"),
            )
            .expect("acquire prepared-startup owner");
            let context = Arc::new(
                build_early_context(&opts, event_test_config(17), &owner)
                    .expect("build prepared-startup context"),
            );
            let preparation =
                start_workspace_preparation(context).expect("start prepared composition root");
            let prepared = preparation
                .join()
                .expect("complete prepared composition root");
            drop(prepared);
            return;
        }
        let workspace = TempDir::new().expect("create workspace");
        let trace = workspace.path().join("startup-stages.json");
        let _opts = event_test_options(&workspace);
        let status = std::process::Command::new(std::env::current_exe().expect("locate test binary"))
            .arg("--exact")
            .arg(
                "adapters::daemon::engine::tests::startup_repair_precedes_extension_discovery_and_watcher_activation",
            )
            .arg("--nocapture")
            .env("TOWER_TEST_STAGE_TRACE_CHILD", "1")
            .env("TOWER_TEST_WORKSPACE", workspace.path())
            .env("TOWER_TEST_PREPARATION_STAGE_TRACE", &trace)
            .status()
            .expect("run isolated stage trace child");
        assert!(status.success(), "stage trace child must succeed");
        let stages: Vec<String> = serde_json::from_slice(
            &std::fs::read(trace).expect("read metadata-only startup stage trace"),
        )
        .expect("decode startup stage trace");
        let expected = [
            "storage_open_reload",
            "workspace_event_repair",
            "watcher_registration",
            "watcher_catch_up",
            "watcher_barrier",
            "extension_discovery",
        ];
        assert_eq!(
            stages.len(),
            expected.len() * 2,
            "both composition roots must emit their complete stage trace"
        );
        for root_stages in stages.chunks_exact(expected.len()) {
            assert_eq!(root_stages, expected, "real startup stage order");
            let position = |stage: &str| {
                root_stages
                    .iter()
                    .position(|candidate| candidate == stage)
                    .unwrap_or_else(|| panic!("missing startup stage {stage}"))
            };
            let repair = position("workspace_event_repair");
            for later in [
                "extension_discovery",
                "watcher_registration",
                "watcher_catch_up",
                "watcher_barrier",
            ] {
                assert!(repair < position(later), "repair must precede {later}");
            }
        }
    }

    #[test]
    fn startup_repair_skips_unchanged_and_pruned_paths() {
        let workspace = TempDir::new().expect("create workspace");
        std::fs::write(workspace.path().join("first.rs"), "first").unwrap();
        let opts = event_test_options(&workspace);
        let workspace_id = workspace_id_for(workspace.path());

        let first = build_engine_with_event_clock(
            &opts,
            event_test_config(1),
            Arc::new(FixedWorkspaceEventClock(Timestamp(10))),
        )
        .expect("build initial engine");
        let events = replay_all(
            &*first.workspace_event_use_case(),
            &workspace_id,
            "first-open",
        );
        assert_eq!(events.len(), 1);
        let unchanged_projection = first
            .state
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .workspace
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .snapshot();
        let repair_store: Arc<dyn crate::ports::WorkspaceEventStorePort + Send + Sync> =
            Arc::new(crate::adapters::workspace_event::InMemoryWorkspaceEventStore::new());
        let repair_clock: Arc<dyn WorkspaceEventClockPort + Send + Sync> =
            Arc::new(FixedWorkspaceEventClock(Timestamp(15)));
        let repair_use_case: Arc<dyn crate::ports::WorkspaceEventUseCase + Send + Sync> =
            Arc::new(crate::ports::WorkspaceEventService::new(
                Arc::clone(&repair_store),
                Arc::clone(&repair_clock),
                crate::domain::RetentionPolicy::new(10, 7, 900).unwrap(),
            ));
        let repair_composition = WorkspaceEventComposition {
            workspace_id: workspace_id.clone(),
            store: repair_store,
            use_case: Arc::clone(&repair_use_case),
            clock: repair_clock,
        };
        repair_workspace_events(
            &unchanged_projection,
            &unchanged_projection,
            &repair_composition,
        )
        .expect("repair unchanged durable projection without a journal entry");
        let repaired = replay_all(
            &*repair_use_case,
            &workspace_id,
            "unchanged-projection-repair",
        );
        assert_eq!(repaired.len(), 1);
        assert_eq!(repaired[0].kind, crate::domain::EventKind::Created);
        assert_eq!(
            repaired[0].origin,
            crate::domain::EventOrigin::StartupReconciliation
        );
        drop(first);

        std::fs::write(workspace.path().join("second.rs"), "second").unwrap();
        let second = build_engine_with_event_clock(
            &opts,
            event_test_config(1),
            Arc::new(FixedWorkspaceEventClock(Timestamp(20))),
        )
        .expect("reopen after a second durable change");
        let use_case = second.workspace_event_use_case();
        let events = replay_all(&*use_case, &workspace_id, "second-open");
        assert_eq!(events.len(), 2);
        use_case
            .run_retention(&workspace_id)
            .expect("prune old event while retaining latest-path state");
        drop(use_case);
        drop(second);

        let reopened = build_engine_with_event_clock(
            &opts,
            event_test_config(1),
            Arc::new(FixedWorkspaceEventClock(Timestamp(30))),
        )
        .expect("reopen unchanged workspace");
        let events = replay_all(
            &*reopened.workspace_event_use_case(),
            &workspace_id,
            "third-open",
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].path.as_str(), "second.rs");
        assert_eq!(
            events[0].cursor,
            crate::domain::EventCursor::new(2).unwrap()
        );
    }

    #[test]
    fn startup_repairs_a_flushed_deletion_missing_from_both_snapshots_once() {
        use crate::ports::StoragePort;
        let workspace = TempDir::new().unwrap();
        let path = workspace.path().join("removed.rs");
        std::fs::write(&path, "content").unwrap();
        let opts = event_test_options(&workspace);
        let id = workspace_id_for(workspace.path());
        let open = || build_engine(&opts, event_test_config(1)).unwrap();
        let engine = open();
        assert_eq!(
            replay_all(&*engine.workspace_event_use_case(), &id, "before").len(),
            1
        );
        drop(engine);

        // Model termination after the VFS deletion is durable, before journal append.
        let (mut storage, projection, _) =
            SledStorageAdapter::open(&workspace.path().join(".tower/db")).unwrap();
        let file = projection
            .get_by_path(&crate::domain::RelativePath::new("removed.rs"))
            .unwrap();
        std::fs::remove_file(path).unwrap();
        storage.delete(file).unwrap();
        storage.shared_database().flush().unwrap();
        drop(storage);
        for _ in 0..2 {
            let engine = open();
            let events = replay_all(&*engine.workspace_event_use_case(), &id, "after");
            assert_eq!(events.len(), 2);
            let deletion = &events[1];
            assert_eq!(deletion.kind, crate::domain::EventKind::Deleted);
            assert_eq!(
                deletion.origin,
                crate::domain::EventOrigin::StartupReconciliation
            );
            assert!(deletion.path.as_str() == "removed.rs");
            assert_eq!(deletion.version, None);
        }
    }

    #[test]
    fn workspace_event_composition_reuses_database_and_parsed_policy() {
        const ROOT_SENTINEL: &str = "ROOT_SENTINEL_DO_NOT_LOG";
        if std::env::var_os("TOWER_TEST_STORAGE_FAILURE_CHILD").is_some() {
            let directory_failure = TempDir::new().expect("create directory failure fixture");
            let root = directory_failure.path().join(ROOT_SENTINEL);
            std::fs::write(&root, b"not a directory").expect("create non-directory root");
            let error = open_storage(&root).expect_err("directory creation must fail");
            assert_eq!(error, "workspace storage directory creation failed: io");
            assert!(!format!("{error:?}").contains(ROOT_SENTINEL));

            let open_failure = TempDir::new().expect("create database failure fixture");
            let root = open_failure.path().join(ROOT_SENTINEL);
            std::fs::create_dir(&root).expect("create database workspace root");
            let (storage, _, _) = open_storage(&root).expect("hold the database lock");
            let error = open_storage(&root).expect_err("second database owner must fail");
            assert_eq!(error, "workspace storage open failed: storage");
            assert!(!format!("{error:?}").contains(ROOT_SENTINEL));
            drop(storage);
            return;
        }

        let workspace = TempDir::new().expect("create workspace");
        std::fs::write(workspace.path().join("startup.rs"), "startup").unwrap();
        let opts = event_test_options(&workspace);
        let config = event_test_config(17);
        let policy = config
            .workspace_events
            .retention_policy()
            .expect("parse workspace event policy");
        assert_eq!(policy.retained_events.get(), 17);
        assert_eq!(policy.subscribers.get(), 7);
        assert_eq!(policy.inactivity_seconds.get(), 900);
        let workspace_id = workspace_id_for(workspace.path());

        let engine = build_engine_with_event_clock(
            &opts,
            event_test_config(17),
            Arc::new(FixedWorkspaceEventClock(Timestamp(41))),
        )
        .expect("compose engine with injected clock");
        let from_handle = engine.workspace_event_use_case();
        let state = engine
            .state
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        let from_state = state
            .workspace_event_use_case()
            .expect("engine state exposes workspace event use case");
        let from_publisher = engine
            ._workspace_event_publisher
            .workspace_event_recording()
            .expect("publisher carries workspace event recording context")
            .use_case;
        assert!(Arc::ptr_eq(&from_handle, &from_state));
        assert!(Arc::ptr_eq(&from_handle, &from_publisher));
        drop(state);
        let checkpoint = from_handle
            .register_subscriber(
                &workspace_id,
                SubscriberId::new("clock-first".to_owned()).unwrap(),
                None,
            )
            .expect("register first subscriber");
        assert_eq!(checkpoint.last_activity, Timestamp(41));
        drop(from_publisher);
        drop(from_state);
        drop(from_handle);
        drop(engine);

        let (storage, _, _) = SledStorageAdapter::open(&workspace.path().join(".tower/db"))
            .expect("reopen projection database");
        let event_store = crate::adapters::workspace_event::SledWorkspaceEventStore::new(
            storage.shared_database(),
        )
        .expect("open workspace event store from shared database");
        assert_eq!(
            event_store.head_cursor(&workspace_id).unwrap().unwrap(),
            crate::domain::EventCursor::new(1).unwrap()
        );
        drop(event_store);
        drop(storage);

        let reopened = build_engine_with_event_clock(
            &opts,
            config,
            Arc::new(FixedWorkspaceEventClock(Timestamp(99))),
        )
        .expect("reopen engine with a new injected clock");
        let checkpoint = reopened
            .workspace_event_use_case()
            .register_subscriber(
                &workspace_id,
                SubscriberId::new("clock-reopen".to_owned()).unwrap(),
                None,
            )
            .expect("register subscriber after reopen");
        assert_eq!(checkpoint.last_activity, Timestamp(99));
        drop(reopened);

        let prepared_workspace = TempDir::new().expect("create prepared workspace");
        std::fs::write(prepared_workspace.path().join("prepared.rs"), "prepared").unwrap();
        let prepared_opts = event_test_options(&prepared_workspace);
        let prepared_config = event_test_config(17);
        let prepared_publisher = Arc::new(CommittedEventPublisher::new(0));
        let readiness = ReadinessController::new(1);
        let cancellation = PreparationCancellation {
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let prepared = prepare_workspace_resources(
            &prepared_opts,
            &prepared_config,
            &readiness,
            &cancellation,
            &StartupInstrumentation::new(),
            Arc::clone(&prepared_publisher),
        )
        .expect("compose prepared-startup workspace resources");
        let prepared_from_handle = prepared.handle.workspace_event_use_case();
        let prepared_state = prepared
            .handle
            .state
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        let prepared_from_state = prepared_state
            .workspace_event_use_case()
            .expect("prepared engine state exposes workspace events");
        let prepared_from_publisher = prepared_publisher
            .workspace_event_recording()
            .expect("prepared publisher carries workspace event context")
            .use_case;
        assert!(Arc::ptr_eq(&prepared_from_handle, &prepared_from_state));
        assert!(Arc::ptr_eq(&prepared_from_handle, &prepared_from_publisher));
        let prepared_workspace_id = workspace_id_for(prepared_workspace.path());
        for subscriber in 0..7 {
            prepared_from_handle
                .register_subscriber(
                    &prepared_workspace_id,
                    SubscriberId::new(format!("prepared-policy-{subscriber}")).unwrap(),
                    None,
                )
                .expect("configured subscriber admission succeeds");
        }
        let configured_subscriber = SubscriberId::new("prepared-policy-6".to_owned()).unwrap();
        assert!(matches!(
            prepared_from_handle
                .replay(&prepared_workspace_id, &configured_subscriber, None, 1)
                .expect("configured subscriber remains available"),
            ReplayOutcome::Page(_)
        ));
        drop(prepared_state);
        drop(prepared_from_publisher);
        drop(prepared_from_state);
        drop(prepared_from_handle);
        drop(prepared);

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(
                "adapters::daemon::engine::tests::workspace_event_composition_reuses_database_and_parsed_policy",
            )
            .arg("--nocapture")
            .env("TOWER_TEST_STORAGE_FAILURE_CHILD", "1")
            .output()
            .expect("capture storage failure diagnostics");
        assert!(
            output.status.success(),
            "storage failure child failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let captured = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!captured.contains(ROOT_SENTINEL));
    }

    fn write_extension_manifest(dir: &Path, name: &str, manifest: &str) {
        let extension_dir = dir.join(name);
        std::fs::create_dir_all(&extension_dir).expect("create extension fixture directory");
        std::fs::write(extension_dir.join("extension.toml"), manifest)
            .expect("write extension fixture manifest");
    }

    fn extension_host_deps() -> HostDeps {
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
    fn reload_runtime_cancellation_is_idempotent_and_joins_cleanup_once() {
        use std::num::NonZeroUsize;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        use extension_protocol::manifest::{CapabilitiesSection, EventsSection};
        use extension_protocol::{Activation, InitResult, ReloadPolicy};

        use crate::application::extension_reload::ReloadTransitionObserver;

        struct RuntimeInstance {
            manifest: ExtensionManifest,
            initialized: InitResult,
        }

        impl crate::domain::extension_host::ExtensionInstance for RuntimeInstance {
            fn manifest(&self) -> &ExtensionManifest {
                &self.manifest
            }

            fn initialized_contract_source(&self) -> Option<(ExtensionManifest, InitResult)> {
                Some((self.manifest.clone(), self.initialized.clone()))
            }

            fn call_tool(
                &mut self,
                _name: &str,
                _params: serde_json::Value,
                _cancellation: &dyn CancellationSignal,
            ) -> Result<serde_json::Value, crate::domain::extension_host::ExtensionCallError>
            {
                Ok(serde_json::Value::Null)
            }

            fn deliver_event(
                &mut self,
                _event: extension_protocol::Event,
            ) -> Result<(), ExtensionFault> {
                Ok(())
            }

            fn shutdown(&mut self) {}
        }

        #[derive(Default)]
        struct CleanupEvidence {
            cleanup: AtomicUsize,
            reap: AtomicUsize,
            join: AtomicUsize,
            terminal_log: AtomicUsize,
        }

        struct RuntimeCandidate {
            manifest: ExtensionManifest,
            initialized: InitResult,
            build_id: ExtensionBuildId,
            routing: Arc<Mutex<Box<dyn crate::domain::extension_host::ExtensionInstance>>>,
            evidence: Arc<CleanupEvidence>,
        }

        impl PreparedReloadCandidate for RuntimeCandidate {
            fn contract_source(&self) -> (&ExtensionManifest, &InitResult) {
                (&self.manifest, &self.initialized)
            }

            fn build_id(&self) -> &ExtensionBuildId {
                &self.build_id
            }

            fn generation(&self) -> ExtensionProcessGeneration {
                ExtensionProcessGeneration::new(2)
            }

            fn routing_instance(
                &self,
            ) -> Arc<Mutex<Box<dyn crate::domain::extension_host::ExtensionInstance>>> {
                Arc::clone(&self.routing)
            }

            fn is_alive(&mut self) -> bool {
                true
            }

            fn into_generation(self: Box<Self>) -> ExtensionGeneration {
                panic!("shutdown before activation cannot consume the candidate")
            }

            fn cleanup(self: Box<Self>, _deadline: Instant) -> Result<(), ReloadReason> {
                self.evidence.cleanup.fetch_add(1, AtomicOrdering::SeqCst);
                self.evidence.reap.fetch_add(1, AtomicOrdering::SeqCst);
                self.evidence.join.fetch_add(1, AtomicOrdering::SeqCst);
                self.evidence
                    .terminal_log
                    .fetch_add(1, AtomicOrdering::SeqCst);
                Ok(())
            }
        }

        struct RuntimeTargets {
            slot: Arc<crate::domain::extension_host::ExtensionSlot>,
            contract: ExtensionContract,
            build_id: ExtensionBuildId,
        }

        impl ReloadTargetPort for RuntimeTargets {
            fn inspect(&self, _extension_id: &ExtensionId) -> ReloadTargetState {
                ReloadTargetState::Running(ReloadTarget {
                    slot: Arc::clone(&self.slot),
                    contract: self.contract.clone(),
                    build_id: self.build_id.clone(),
                    generation: ExtensionProcessGeneration::new(1),
                    state_owned: false,
                })
            }
        }

        struct RuntimeCandidates(Mutex<Option<Box<dyn PreparedReloadCandidate>>>);

        impl ReloadCandidatePort for RuntimeCandidates {
            fn prepare(
                &self,
                _extension_id: &ExtensionId,
                _generation: ExtensionProcessGeneration,
                _initialize_deadline: Instant,
                _cancellation: &dyn CancellationSignal,
            ) -> Result<Box<dyn PreparedReloadCandidate>, ReloadReason> {
                Ok(self.0.lock().unwrap().take().expect("one candidate"))
            }

            fn retire(
                &self,
                _generation: ExtensionGeneration,
                _cleanup_deadline: Instant,
            ) -> Result<(), ReloadReason> {
                panic!("shutdown before activation cannot retire a generation")
            }
        }

        #[derive(Default)]
        struct RuntimeEvents {
            aborts: AtomicUsize,
        }

        impl ReloadEventPort for RuntimeEvents {
            fn begin(
                &self,
                _extension_id: &ExtensionId,
                _generation: ExtensionProcessGeneration,
                _capacity: NonZeroUsize,
            ) -> Result<ReloadFenceToken, ReloadReason> {
                Ok(ReloadFenceToken::new(1))
            }

            fn catch_up(
                &self,
                _fence: ReloadFenceToken,
                _candidate: &dyn PreparedReloadCandidate,
                _deadline: Instant,
                _cancellation: &dyn CancellationSignal,
            ) -> Result<(), ReloadReason> {
                Ok(())
            }

            fn activate(
                &self,
                _fence: ReloadFenceToken,
                _activation: Arc<ReloadActivation>,
                _cancellation: &dyn CancellationSignal,
            ) -> Result<(), ReloadReason> {
                panic!("held active call keeps reload in drain")
            }

            fn abort(&self, _fence: ReloadFenceToken) {
                self.aborts.fetch_add(1, AtomicOrdering::SeqCst);
            }
        }

        struct RuntimeClock;

        impl ReloadClock for RuntimeClock {
            fn now(&self) -> Instant {
                Instant::now()
            }

            fn remaining(&self, deadline: Instant) -> Duration {
                deadline.saturating_duration_since(Instant::now())
            }
        }

        struct RuntimeObserver {
            paused: Mutex<Option<mpsc::Sender<()>>>,
            restored: AtomicUsize,
        }

        impl ReloadTransitionObserver for RuntimeObserver {
            fn admission_paused(&self, _extension_id: &ExtensionId) {
                if let Some(sender) = self.paused.lock().unwrap().take() {
                    sender.send(()).expect("report admission pause");
                }
            }

            fn admission_restored(&self, _extension_id: &ExtensionId) {
                self.restored.fetch_add(1, AtomicOrdering::SeqCst);
            }
        }

        let manifest = ExtensionManifest {
            name: "reloadable".to_owned(),
            version: "1.0.0".to_owned(),
            command: vec!["fixture".to_owned()],
            activation: Activation::Lazy,
            tools: Vec::new(),
            events: EventsSection::default(),
            capabilities: CapabilitiesSection::default(),
            reload: ReloadPolicy::Stateless,
        };
        let initialized = InitResult {
            tools: Vec::new(),
            events: Vec::new(),
            capabilities: Vec::new(),
        };
        let active_build = ExtensionBuildId::from_digest([1; 32]);
        let candidate_build = ExtensionBuildId::from_digest([2; 32]);
        let active_generation = ExtensionGeneration::new(
            Box::new(RuntimeInstance {
                manifest: manifest.clone(),
                initialized: initialized.clone(),
            }),
            active_build.clone(),
            ExtensionProcessGeneration::new(1),
        );
        let mut registry = ExtensionRegistry::new();
        registry
            .register_generation(active_generation)
            .expect("register active generation");
        let slot = crate::ports::ExtensionHostPort::extension_slot(
            &registry,
            &ExtensionId::new("reloadable"),
        )
        .expect("reloadable slot");
        let held_call = slot
            .acquire_call(&crate::domain::NeverCancelled)
            .expect("hold one active call across cancellation");
        let evidence = Arc::new(CleanupEvidence::default());
        let candidate = RuntimeCandidate {
            manifest: manifest.clone(),
            initialized: initialized.clone(),
            build_id: candidate_build,
            routing: Arc::new(Mutex::new(Box::new(RuntimeInstance {
                manifest: manifest.clone(),
                initialized: initialized.clone(),
            }))),
            evidence: Arc::clone(&evidence),
        };
        let events = Arc::new(RuntimeEvents::default());
        let (paused_tx, paused_rx) = mpsc::channel();
        let observer = Arc::new(RuntimeObserver {
            paused: Mutex::new(Some(paused_tx)),
            restored: AtomicUsize::new(0),
        });
        let state = Arc::new(ReloadRuntimeState::new());
        let coordinator = Arc::new(
            ReloadCoordinator::new(
                Arc::new(RuntimeTargets {
                    slot: Arc::clone(&slot),
                    contract: ExtensionContract::from_initialized(&manifest, &initialized)
                        .expect("valid active contract"),
                    build_id: active_build.clone(),
                }),
                Arc::new(RuntimeCandidates(Mutex::new(Some(Box::new(candidate))))),
                Arc::clone(&events) as Arc<dyn ReloadEventPort>,
                Arc::new(RuntimeClock),
                Some(crate::application::extension_reload::ReloadBounds {
                    operation: Duration::from_secs(5),
                    initialize: Duration::from_secs(5),
                    drain: Duration::from_secs(5),
                    event_buffer_capacity: NonZeroUsize::new(8).unwrap(),
                }),
            )
            .with_registration(Arc::clone(&state) as Arc<dyn ReloadRegistration>)
            .with_transition_observer(Arc::clone(&observer) as Arc<dyn ReloadTransitionObserver>),
        );
        let runtime = Arc::new(ReloadRuntime::new(coordinator, Arc::clone(&state)));
        let reload_coordinator = Arc::clone(&runtime.coordinator);
        let reload = std::thread::spawn(move || {
            reload_coordinator.reload(
                &crate::application::extension_reload::ReloadRequest {
                    extension_id: ExtensionId::new("reloadable"),
                },
                &crate::domain::NeverCancelled,
            )
        });
        paused_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("real reload reaches paused admission");

        let callers_ready = Arc::new(Barrier::new(3));
        let (joined_tx, joined_rx) = mpsc::channel();
        let callers = (0..2)
            .map(|_| {
                let runtime = Arc::clone(&runtime);
                let callers_ready = Arc::clone(&callers_ready);
                let joined_tx = joined_tx.clone();
                std::thread::spawn(move || {
                    callers_ready.wait();
                    runtime.cancel_and_join();
                    let terminal = runtime.state.cleanup_handles.lock().unwrap().terminal;
                    joined_tx.send(terminal).expect("report joined cleanup");
                })
            })
            .collect::<Vec<_>>();
        drop(joined_tx);
        callers_ready.wait();
        let first = joined_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first cancellation caller joins cleanup");
        let second = joined_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("second cancellation caller joins the same cleanup");
        assert_eq!(first, Some(ReloadRuntimeTerminal::DaemonStopping));
        assert_eq!(
            second, first,
            "concurrent callers preserve one terminal state"
        );
        for caller in callers {
            caller
                .join()
                .expect("concurrent cancellation caller joins the same cleanup");
        }
        runtime.cancel_and_join();
        runtime.cancel_and_join();
        assert_eq!(
            reload.join().expect("reload request joins"),
            Err(crate::application::extension_reload::ReloadError::Cancelled)
        );
        drop(held_call);

        let handles = state
            .cleanup_handles
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        assert!(handles.stopping);
        assert!(handles.active.is_empty());
        assert_eq!(handles.terminal, first);
        assert!(state.cancellation.load(Ordering::Acquire));
        drop(handles);
        assert!(state.register().is_none(), "registration remains closed");
        assert_eq!(events.aborts.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(observer.restored.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(evidence.cleanup.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(evidence.reap.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(evidence.join.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(evidence.terminal_log.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(slot.current_generation().build_id(), &active_build);
        slot.acquire_call(&crate::domain::NeverCancelled)
            .expect("original route is restored after cancellation");
    }

    #[test]
    fn daemon_reload_events_release_committed_fence_when_activation_ack_fails() {
        struct TestInstance(ExtensionManifest);

        impl crate::domain::extension_host::ExtensionInstance for TestInstance {
            fn manifest(&self) -> &ExtensionManifest {
                &self.0
            }

            fn call_tool(
                &mut self,
                _name: &str,
                _params: serde_json::Value,
                _cancellation: &dyn crate::domain::CancellationSignal,
            ) -> Result<serde_json::Value, crate::domain::extension_host::ExtensionCallError>
            {
                Ok(serde_json::Value::Null)
            }

            fn deliver_event(
                &mut self,
                _event: extension_protocol::Event,
            ) -> Result<(), ExtensionFault> {
                Ok(())
            }

            fn shutdown(&mut self) {}
        }

        struct TestCandidate {
            manifest: ExtensionManifest,
            initialized: extension_protocol::InitResult,
            build_id: ExtensionBuildId,
            generation: ExtensionProcessGeneration,
            routing: Arc<Mutex<Box<dyn crate::domain::extension_host::ExtensionInstance>>>,
            owned: Option<ExtensionGeneration>,
        }

        impl PreparedReloadCandidate for TestCandidate {
            fn contract_source(&self) -> (&ExtensionManifest, &extension_protocol::InitResult) {
                (&self.manifest, &self.initialized)
            }

            fn build_id(&self) -> &ExtensionBuildId {
                &self.build_id
            }

            fn generation(&self) -> ExtensionProcessGeneration {
                self.generation
            }

            fn routing_instance(
                &self,
            ) -> Arc<Mutex<Box<dyn crate::domain::extension_host::ExtensionInstance>>> {
                Arc::clone(&self.routing)
            }

            fn is_alive(&mut self) -> bool {
                true
            }

            fn into_generation(mut self: Box<Self>) -> ExtensionGeneration {
                self.owned.take().expect("candidate generation")
            }

            fn cleanup(self: Box<Self>, _deadline: Instant) -> Result<(), ReloadReason> {
                Ok(())
            }
        }

        let manifest: ExtensionManifest = toml::from_str(
            r#"
name = "fence_cleanup"
version = "0.1.0"
command = ["unused"]
activation = "eager"
reload = "stateless"
"#,
        )
        .unwrap();
        let initialized = extension_protocol::InitResult {
            tools: Vec::new(),
            events: Vec::new(),
            capabilities: Vec::new(),
        };
        let publisher = Arc::new(CommittedEventPublisher::new(1));
        let (_ordered, delivery) = {
            let _commit = publisher.commit_lock();
            super::super::delivery::OrderedExtension::spawn(
                Box::new(TestInstance(manifest.clone())),
                Arc::clone(&publisher),
                Vec::new(),
                false,
            )
            .unwrap()
        };
        let mut registry = ExtensionRegistry::new();
        registry
            .register_generation(ExtensionGeneration::new(
                Box::new(TestInstance(manifest.clone())),
                ExtensionBuildId::from_digest([1; 32]),
                ExtensionProcessGeneration::new(1),
            ))
            .unwrap();
        let slot = registry
            .extension_slot(&ExtensionId::new("fence_cleanup"))
            .unwrap();
        let token = slot
            .try_begin_reload(ExtensionProcessGeneration::new(1))
            .unwrap();
        slot.pause_admission(&token).unwrap();
        let candidate_instance: Arc<
            Mutex<Box<dyn crate::domain::extension_host::ExtensionInstance>>,
        > = Arc::new(Mutex::new(Box::new(TestInstance(manifest.clone()))));
        let candidate = TestCandidate {
            manifest: manifest.clone(),
            initialized,
            build_id: ExtensionBuildId::from_digest([2; 32]),
            generation: ExtensionProcessGeneration::new(2),
            routing: candidate_instance,
            owned: Some(ExtensionGeneration::new(
                Box::new(TestInstance(manifest)),
                ExtensionBuildId::from_digest([2; 32]),
                ExtensionProcessGeneration::new(2),
            )),
        };
        let activation = Arc::new(ReloadActivation::new_for_test(
            slot,
            token,
            Box::new(candidate),
            Instant::now() + Duration::from_secs(1),
        ));
        activation.commit().unwrap();
        let fence = ReloadFenceToken::new(9);
        let events = DaemonReloadEvents {
            state: Arc::new(RwLock::new(EngineState::new(
                ProjectWorkspace::new(),
                InvertedIndex::new(),
                Box::new(crate::adapters::InMemoryStorage::new()),
                Box::new(crate::adapters::InMemoryFs::new()),
            ))),
            publisher,
            next_fence: AtomicU64::new(10),
            fences: Mutex::new(HashMap::from([(
                fence.get(),
                ReloadDeliveryState {
                    extension_id: ExtensionId::new("fence_cleanup"),
                    candidate_generation: ExtensionProcessGeneration::new(2),
                    delivery,
                },
            )])),
            #[cfg(feature = "startup-test-hooks")]
            recorder: HostReloadDeliveryRecorder,
        };

        assert!(
            events
                .activate(fence, activation, &crate::domain::NeverCancelled)
                .is_err(),
            "the FIFO cannot acknowledge an activation that was already committed"
        );
        assert!(
            events
                .fences
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .is_empty(),
            "a committed activation must release its production fence despite ack failure"
        );
    }

    struct RegistryLockProbeExtension {
        manifest: ExtensionManifest,
        registry: std::sync::Weak<RwLock<ExtensionRegistry>>,
        event_write_lock_available: Arc<Mutex<Option<bool>>>,
    }

    impl crate::domain::extension_host::ExtensionInstance for RegistryLockProbeExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn call_tool(
            &mut self,
            _name: &str,
            _params: serde_json::Value,
            _cancellation: &dyn crate::domain::CancellationSignal,
        ) -> Result<serde_json::Value, crate::domain::extension_host::ExtensionCallError> {
            let registry = self.registry.upgrade().expect("registry remains alive");
            let write_lock_available = registry.try_write().is_ok();
            Ok(serde_json::Value::Bool(write_lock_available))
        }

        fn deliver_event(
            &mut self,
            _event: extension_protocol::Event,
        ) -> Result<(), ExtensionFault> {
            let registry = self.registry.upgrade().expect("registry remains alive");
            *self.event_write_lock_available.lock().unwrap() = Some(registry.try_write().is_ok());
            Ok(())
        }

        fn shutdown(&mut self) {}
    }

    #[test]
    fn shared_extension_host_releases_registry_lock_before_invocation() {
        let registry = Arc::new(RwLock::new(ExtensionRegistry::new()));
        let event_write_lock_available = Arc::new(Mutex::new(None));
        let manifest = toml::from_str::<ExtensionManifest>(
            r#"
name = "lock_probe"
version = "0.1.0"
command = ["unused"]
activation = "eager"

[[tools]]
name = "probe"
description = "probe registry lock ownership"
schema_json = '{}'
"#,
        )
        .unwrap();
        registry
            .write()
            .unwrap()
            .register_generation(crate::domain::extension_host::ExtensionGeneration::new(
                Box::new(RegistryLockProbeExtension {
                    manifest,
                    registry: Arc::downgrade(&registry),
                    event_write_lock_available,
                }),
                crate::domain::extension_host::ExtensionBuildId::from_digest([7; 32]),
                crate::domain::extension_host::ExtensionProcessGeneration::new(1),
            ))
            .unwrap();
        let host = SharedExtensionHost(Arc::clone(&registry));

        assert_eq!(
            host.invoke(
                "probe",
                serde_json::Value::Null,
                &crate::domain::NeverCancelled
            ),
            Ok(serde_json::Value::Bool(true))
        );
        assert_eq!(
            host.invoke_extension(
                &ExtensionId::new("lock_probe"),
                "probe",
                serde_json::Value::Null,
                &crate::domain::NeverCancelled,
            ),
            Ok(serde_json::Value::Bool(true))
        );
    }

    #[test]
    fn shared_extension_host_releases_registry_lock_before_event_delivery() {
        let registry = Arc::new(RwLock::new(ExtensionRegistry::new()));
        let event_write_lock_available = Arc::new(Mutex::new(None));
        let manifest = toml::from_str::<ExtensionManifest>(
            r#"
name = "event_lock_probe"
version = "0.1.0"
command = ["unused"]
activation = "eager"

[events]
subscribe = ["event/fileIndexed"]
"#,
        )
        .unwrap();
        registry
            .write()
            .unwrap()
            .register_generation(crate::domain::extension_host::ExtensionGeneration::new(
                Box::new(RegistryLockProbeExtension {
                    manifest,
                    registry: Arc::downgrade(&registry),
                    event_write_lock_available: Arc::clone(&event_write_lock_available),
                }),
                crate::domain::extension_host::ExtensionBuildId::from_digest([8; 32]),
                crate::domain::extension_host::ExtensionProcessGeneration::new(1),
            ))
            .unwrap();
        let host = SharedExtensionHost(Arc::clone(&registry));

        host.on_file_indexed(
            crate::domain::FileId::new_for_testing(1, 0),
            &crate::domain::RelativePath::new("src/lib.rs"),
        );

        assert_eq!(*event_write_lock_available.lock().unwrap(), Some(true));
    }

    #[test]
    fn semantic_context_initialization_preserves_validated_effective_config_across_restart() {
        let workspace = TempDir::new().expect("create workspace");
        std::fs::create_dir_all(workspace.path().join(".tower")).unwrap();
        std::fs::write(
            workspace.path().join(".tower/config.toml"),
            "[semantic_context]\nenabled=true\n\
             [semantic_context.embedding]\nbase_url=\"https://embeddings.example/v1\"\nallow_remote=true\napi_key_env=\"TOWER_EMBEDDING_KEY\"\ndimensions=768\n\
             [semantic_context.timeouts]\nsearch_ms=1200\nreindex_ms=90000\n\
             [semantic_context.chunking]\ntarget_bytes=8192\noverlap_bytes=1024\nmax_file_bytes=4194304\n",
        )
        .unwrap();
        let first = extension_init_configs(
            &load(workspace.path()).expect("first startup loads valid semantic configuration"),
        )
        .expect("validated semantic DTO")
        .remove("semantic_context")
        .expect("semantic extension initialization config");
        let restarted = extension_init_configs(
            &load(workspace.path()).expect("restart reloads semantic configuration from disk"),
        )
        .expect("restart semantic DTO")
        .remove("semantic_context")
        .expect("restart preserves semantic config");
        let expected = serde_json::json!({
            "enabled": true,
            "embedding": {
                "provider": "openai_compatible",
                "base_url": "https://embeddings.example/v1",
                "model": "nomic-embed-text",
                "timeout_ms": 30000,
                "batch_size": 32,
                "dimensions": 768,
                "allow_remote": true,
                "api_key_env": "TOWER_EMBEDDING_KEY"
            },
            "timeouts": {"search_ms": 1200, "reindex_ms": 90000},
            "chunking": {
                "target_bytes": 8192,
                "overlap_bytes": 1024,
                "max_file_bytes": 4194304
            },
            "store": {
                "backend": "sqlite",
                "path": ".tower/semantic_context/index.sqlite3"
            }
        });
        assert_eq!(first, expected);
        assert_eq!(
            serde_json::to_vec(&first).unwrap(),
            serde_json::to_vec(&restarted).unwrap()
        );
        assert!(!serde_json::to_string(&first).unwrap().contains("secret"));

        let defaults = TempDir::new().expect("create omitted-defaults workspace");
        std::fs::create_dir_all(defaults.path().join(".tower")).unwrap();
        std::fs::write(
            defaults.path().join(".tower/config.toml"),
            "[semantic_context]\nenabled=true\n",
        )
        .unwrap();
        let explicit_defaults = TempDir::new().expect("create explicit-defaults workspace");
        std::fs::create_dir_all(explicit_defaults.path().join(".tower")).unwrap();
        std::fs::write(
            explicit_defaults.path().join(".tower/config.toml"),
            "[semantic_context]\nenabled=true\n\
             [semantic_context.embedding]\nprovider=\"openai_compatible\"\nbase_url=\"http://127.0.0.1:11434/v1\"\nmodel=\"nomic-embed-text\"\ntimeout_ms=30000\nbatch_size=32\nallow_remote=false\n\
             [semantic_context.timeouts]\nsearch_ms=30000\n\
             [semantic_context.chunking]\ntarget_bytes=4096\noverlap_bytes=512\nmax_file_bytes=2097152\n\
             [semantic_context.store]\nbackend=\"sqlite\"\n",
        )
        .unwrap();
        let omitted = extension_init_configs(
            &load(defaults.path()).expect("omitted defaults load on first startup"),
        )
        .expect("omitted defaults form an initialization DTO")
        .remove("semantic_context")
        .expect("semantic DTO is registered for omitted defaults");
        let explicit = extension_init_configs(
            &load(explicit_defaults.path()).expect("explicit defaults load on restart"),
        )
        .expect("explicit defaults form an initialization DTO")
        .remove("semantic_context")
        .expect("semantic DTO is registered for explicit defaults");
        let expected_defaults = serde_json::json!({
            "enabled": true,
            "embedding": {
                "provider": "openai_compatible",
                "base_url": "http://127.0.0.1:11434/v1",
                "model": "nomic-embed-text",
                "timeout_ms": 30000,
                "batch_size": 32,
                "allow_remote": false
            },
            "timeouts": {"search_ms": 30000},
            "chunking": {
                "target_bytes": 4096,
                "overlap_bytes": 512,
                "max_file_bytes": 2097152
            },
            "store": {
                "backend": "sqlite",
                "path": ".tower/semantic_context/index.sqlite3"
            }
        });
        assert_eq!(omitted, expected_defaults);
        assert_eq!(
            serde_json::to_vec(&omitted).unwrap(),
            serde_json::to_vec(&explicit).unwrap(),
            "omitted defaults and explicit equal defaults serialize identically"
        );
    }

    #[test]
    fn early_context_preserves_project_snapshot_before_preparation_consumes_config() {
        let workspace = TempDir::new().expect("create source workspace");
        let target = TempDir::new().expect("create target workspace");
        let config_dir = workspace.path().join(".tower");
        std::fs::create_dir_all(&config_dir).expect("create source configuration directory");
        std::fs::write(
            config_dir.join("config.toml"),
            format!(
                "[projects]\nexternal_availability_timeout_secs = 37\n\
                 [[projects.queryable]]\nid = \"snapshot-id\"\nname = \"Snapshot target\"\npath = {:?}\n",
                target.path().to_string_lossy(),
            ),
        )
        .expect("write source configuration");
        let config = load(workspace.path()).expect("load source configuration");
        let owner = WorkspaceDaemonOwner::acquire(workspace.path()).expect("acquire source owner");
        let opts = GlobalOpts {
            workspace_dir: Some(workspace.path().to_path_buf()),
            extensions_dir: None,
        };

        let context = build_early_context(&opts, config, &owner).expect("build early context");

        // The context has taken ownership of the loaded configuration. A later
        // on-disk edit must not reload or alter its generation-owned snapshot.
        std::fs::write(
            config_dir.join("config.toml"),
            "[projects]\nexternal_availability_timeout_secs = 1\n",
        )
        .expect("replace source configuration after snapshot");
        assert_eq!(context.workspace_root(), workspace.path());
        assert_eq!(
            context.external_availability_timeout(),
            Duration::from_secs(37)
        );
        let projects: Vec<_> = context.queryable_projects().iter().collect();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].id.as_str(), "snapshot-id");
        assert_eq!(projects[0].name, "Snapshot target");
        assert_eq!(projects[0].resolved_path, target.path());
    }

    #[test]
    fn early_daemon_context_retains_enabled_shell_policy() {
        let workspace = TempDir::new().expect("create workspace");
        let config_dir = workspace.path().join(".tower");
        std::fs::create_dir_all(&config_dir).expect("create configuration directory");
        std::fs::write(
            config_dir.join("config.toml"),
            "[shell]\nenabled = true\ntimeout_secs = 9\nstdout_max_bytes = 17\nstderr_max_bytes = 23\n\
             [[shell.commands]]\nname = \"check\"\nargv = [\"cargo\", \"check\"]\n",
        )
        .expect("write shell configuration");
        let config = load(workspace.path()).expect("load shell configuration");
        let expected = config.shell.clone();
        let owner = WorkspaceDaemonOwner::acquire(workspace.path()).expect("acquire owner");
        let opts = GlobalOpts {
            workspace_dir: Some(workspace.path().to_path_buf()),
            extensions_dir: None,
        };
        let context = Arc::new(
            build_early_context(&opts, config, &owner).expect("build early daemon context"),
        );

        let preparation =
            start_workspace_preparation(Arc::clone(&context)).expect("start workspace preparation");
        assert!(
            context
                .config
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .is_none()
        );
        assert_eq!(context.shell_policy().as_deref(), Some(&expected));
        drop(preparation);
    }

    use crate::adapters::extension::timeout_test_support::{
        assert_timeout_after, timeout_manifest,
    };

    #[test]
    fn storage_rewrite_delta_is_added_to_collected_reconciliation_metrics() {
        let metrics = ReconciliationMetrics {
            content_reads: 2,
            content_hashes: 1,
            file_record_rewrites: 0,
        };

        assert_eq!(
            with_storage_rewrite_delta(metrics, 7, 9).file_record_rewrites,
            2
        );
    }

    #[test]
    fn lsp_request_timeout_provides_a_business_deadline_before_supervision() {
        let tower_config = TowerConfig {
            lsp: LspConfig {
                servers: BTreeMap::from([(
                    "rust".to_owned(),
                    LspServerConfig {
                        command: "rust-analyzer".to_owned(),
                        extensions: vec!["rs".to_owned()],
                        args: vec!["--log-file".to_owned(), "log with spaces".to_owned()],
                    },
                )]),
                idle_timeout: Some(std::time::Duration::from_secs(45)),
            },
            extensions: crate::adapters::config::ExtensionConfig {
                request_timeout_secs: Some(5),
                initialize: BTreeMap::from([(
                    "other".to_owned(),
                    serde_json::Map::from_iter([("preserved".to_owned(), serde_json::json!(true))]),
                )]),
                ..crate::adapters::config::ExtensionConfig::default()
            },
            ..TowerConfig::default()
        };

        let init_configs = extension_init_configs(&tower_config).expect("valid LSP budget");

        assert_eq!(
            init_configs.get("lsp"),
            Some(&serde_json::json!({
                "servers": {
                    "rust": {
                        "command": "rust-analyzer",
                        "extensions": ["rs"],
                        "args": ["--log-file", "log with spaces"],
                    },
                },
                "idle_timeout_secs": 45,
                "diagnostics_timeout_secs": 4,
            }))
        );
        assert_eq!(
            init_configs.get("other"),
            Some(&serde_json::json!({"preserved": true}))
        );
        assert_eq!(
            tower_config.extensions.request_timeout(),
            Some(Duration::from_secs(5))
        );
        let supervision_timeouts =
            crate::adapters::extension::discovery::ExtensionRequestTimeouts::with_lint(
                tower_config
                    .extensions
                    .request_timeout()
                    .expect("configured extension timeout"),
                tower_config
                    .lint_request_timeout()
                    .expect("valid unrelated lint timeout")
                    .expect("configured lint supervision timeout"),
            );
        assert_eq!(
            supervision_timeouts.for_extension("other"),
            Some(Duration::from_secs(5))
        );
    }

    #[test]
    fn non_lsp_configurations_preserve_small_global_deadlines() {
        {
            let request_timeout_secs = 1;
            let workspace = TempDir::new().expect("create empty-LSP workspace");
            let config_dir = workspace.path().join(".tower");
            std::fs::create_dir_all(&config_dir).expect("create config directory");
            std::fs::write(
                config_dir.join("config.toml"),
                format!(
                    "[extensions]\nrequest_timeout_secs = {request_timeout_secs}\n\
                     [extensions.initialize.other]\npreserved = true\n"
                ),
            )
            .expect("write empty-LSP configuration");

            let config = load(workspace.path()).expect("enabled empty LSP must be exempt");
            let init_configs = extension_init_configs(&config).expect("empty LSP is exempt");
            assert_eq!(
                config.extensions.request_timeout(),
                Some(Duration::from_secs(request_timeout_secs))
            );
            assert_eq!(
                init_configs.get("lsp"),
                Some(&serde_json::json!({
                    "servers": {},
                    "idle_timeout_secs": null,
                    "diagnostics_timeout_secs": null,
                }))
            );
            assert_eq!(
                init_configs.get("other"),
                Some(&serde_json::json!({"preserved": true}))
            );

            let disabled_workspace = TempDir::new().expect("create disabled-LSP workspace");
            let disabled_config_dir = disabled_workspace.path().join(".tower");
            std::fs::create_dir_all(&disabled_config_dir).expect("create config directory");
            std::fs::write(
                disabled_config_dir.join("config.toml"),
                format!(
                    "[extensions]\nrequest_timeout_secs = {request_timeout_secs}\ndisabled = [\"lsp\"]\n\
                     [extensions.initialize.other]\npreserved = true\n\
                     [lsp.rust]\ncommand = \"rust-analyzer\"\nextensions = [\"rs\"]\n"
                ),
            )
            .expect("write disabled-LSP configuration");

            let disabled_config =
                load(disabled_workspace.path()).expect("disabled LSP must be exempt");
            let disabled_init_configs =
                extension_init_configs(&disabled_config).expect("disabled LSP is exempt");
            assert_eq!(
                disabled_config.extensions.request_timeout(),
                Some(Duration::from_secs(request_timeout_secs))
            );
            assert!(
                !disabled_init_configs.contains_key("lsp"),
                "disabled LSP must not receive generated initialization configuration"
            );
            assert_eq!(
                disabled_init_configs.get("other"),
                Some(&serde_json::json!({"preserved": true}))
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn invalid_lsp_request_timeout_prevents_extension_spawn() {
        for request_timeout_secs in [0, 1] {
            let workspace = TempDir::new().expect("create workspace");
            let extensions = workspace.path().join("extensions");
            let marker = workspace
                .path()
                .join(format!("spawned-{request_timeout_secs}"));
            let private_marker = workspace
                .path()
                .join(format!("spawned-{request_timeout_secs}.private"));
            let script = workspace
                .path()
                .join(format!("marker-{request_timeout_secs}.sh"));
            std::fs::write(
                &script,
                format!(
                    "printf spawned > '{}'\nmv '{}' '{}'\nprintf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{{\"type\":\"Initialized\",\"data\":{{\"tools\":[],\"events\":[],\"capabilities\":[]}}}}}}'\n",
                    private_marker.display(),
                    private_marker.display(),
                    marker.display(),
                ),
            )
            .expect("write eager marker sidecar");
            write_extension_manifest(
                &extensions,
                "lsp",
                &format!(
                    "name = \"lsp\"\nversion = \"0.1.0\"\ncommand = [\"/bin/sh\", \"{}\"]\nactivation = \"eager\"\n",
                    script.display()
                ),
            );
            let config = TowerConfig {
                lsp: LspConfig {
                    servers: BTreeMap::from([(
                        "rust".to_owned(),
                        LspServerConfig {
                            command: "rust-analyzer".to_owned(),
                            extensions: vec!["rs".to_owned()],
                            args: vec![],
                        },
                    )]),
                    idle_timeout: None,
                },
                extensions: crate::adapters::config::ExtensionConfig {
                    request_timeout_secs: Some(request_timeout_secs),
                    ..crate::adapters::config::ExtensionConfig::default()
                },
                ..TowerConfig::default()
            };
            let opts = GlobalOpts {
                workspace_dir: Some(workspace.path().to_path_buf()),
                extensions_dir: Some(extensions),
            };

            let error = match build_engine(&opts, config) {
                Ok(_) => panic!("invalid LSP budget {request_timeout_secs} must fail assembly"),
                Err(error) => error,
            };
            assert!(
                error.contains("invalid LSP diagnostics deadline")
                    && error.contains(&request_timeout_secs.to_string())
                    && error.contains("1-second supervision margin"),
                "unexpected error: {error}"
            );
            let deadline = std::time::Instant::now() + Duration::from_millis(100);
            while std::time::Instant::now() < deadline {
                assert!(
                    !marker.exists(),
                    "invalid configuration spawned the sidecar"
                );
                std::thread::yield_now();
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn lsp_business_timeout_returns_before_host_supervision_without_quarantine() {
        let workspace = TempDir::new().expect("create workspace");
        std::fs::create_dir_all(workspace.path().join("src")).unwrap();
        std::fs::write(workspace.path().join("src/lib.rs"), "fn main() {}\n").unwrap();
        let extensions = workspace.path().join("extensions");
        let extension_dir = extensions.join("lsp");
        std::fs::create_dir_all(&extension_dir).unwrap();
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let lsp_extension = root.join("target/debug/lsp_extension");
        let log = workspace.path().join("fake_lsp.log");
        let pids = workspace.path().join("fake_lsp.pids");
        std::fs::write(
            extension_dir.join("extension.toml"),
            format!(
                "name = \"lsp\"\nversion = \"0.1.0\"\ncommand = [{}]\nactivation = \"eager\"\n\n[events]\nsubscribe = [\"event/fileChanged\", \"event/fileDeleted\"]\n\n[capabilities]\nrequired = [\"read_file\", \"notify\", \"log\", \"request_apply_edits\"]\n\n[[tools]]\nname = \"diagnostics\"\ndescription = \"diagnostics\"\nschema_json = '{{\"type\":\"object\"}}'\n",
                serde_json::to_string(&lsp_extension).unwrap(),
            ),
        )
        .unwrap();
        let config = TowerConfig {
            lsp: LspConfig {
                servers: BTreeMap::from([(
                    "rust".to_owned(),
                    LspServerConfig {
                        command: fixture_lsp_server::binary_path()
                            .to_string_lossy()
                            .into_owned(),
                        extensions: vec!["rs".to_owned()],
                        args: vec![
                            "diagnostics_timeout".to_owned(),
                            log.to_string_lossy().into_owned(),
                            pids.to_string_lossy().into_owned(),
                        ],
                    },
                )]),
                idle_timeout: None,
            },
            extensions: crate::adapters::config::ExtensionConfig {
                request_timeout_secs: Some(3),
                ..crate::adapters::config::ExtensionConfig::default()
            },
            ..TowerConfig::default()
        };
        let opts = GlobalOpts {
            workspace_dir: Some(workspace.path().to_path_buf()),
            extensions_dir: Some(extensions),
        };
        let engine = build_engine(&opts, config).expect("assemble real LSP sidecar");

        for _ in 0..2 {
            let started = std::time::Instant::now();
            let error = engine
                .ext_registry
                .read()
                .unwrap_or_else(|poison| poison.into_inner())
                .invoke(
                    "diagnostics",
                    serde_json::json!({"path": "src/lib.rs"}),
                    &crate::domain::NeverCancelled,
                )
                .expect_err("fixture must report a diagnostics timeout");
            let InvokeError::Application(application) = error else {
                panic!("diagnostics timeout must be an application error, not a transport fault");
            };
            let outcome: extension_protocol::LspOutcome = serde_json::from_value(
                application
                    .data
                    .as_ref()
                    .and_then(|data| data.get("outcome"))
                    .cloned()
                    .expect("application error must include an LSP outcome payload"),
            )
            .expect("application error outcome must match the LSP protocol schema");
            assert_eq!(
                outcome.code,
                extension_protocol::LspOutcomeCode::ServerTimeout
            );
            assert!(started.elapsed() < Duration::from_secs(3));
        }
    }

    #[test]
    fn lint_host_deadline_override_preserves_other_extensions() {
        let tower_config: TowerConfig = toml::from_str(
            r#"
[extensions]
request_timeout_secs = 1

[lint.rust]
command = "cargo"
timeout_secs = 2
extensions = ["rs"]
format = "rustc-json"
target = "append"
"#,
        )
        .expect("valid daemon lint configuration");

        let global = tower_config.extensions.request_timeout();
        let lint = tower_config
            .lint_request_timeout()
            .expect("valid lint deadline must be derived by daemon assembly");
        assert_eq!(global, Some(Duration::from_secs(1)));
        assert_eq!(lint, Some(Duration::from_secs(5)));

        let extensions = TempDir::new().expect("create extension fixture root");
        write_extension_manifest(extensions.path(), "lint", &timeout_manifest("lint", "lazy"));
        write_extension_manifest(
            extensions.path(),
            "other",
            &timeout_manifest("other", "lazy"),
        );
        let mut instances = Vec::new();

        crate::adapters::extension::discovery::load_extensions_with_register_cancellable_with_timeouts(
            &[extensions.path().to_path_buf()],
            &[],
            extension_host_deps(),
            crate::adapters::extension::discovery::ExtensionRequestTimeouts::with_lint(
                global.expect("configured global timeout"),
                lint.expect("configured lint timeout"),
            ),
            &[],
            &crate::adapters::extension::ExtensionInitConfigMap::new(),
            None,
            |instance, name, _| instances.push((name.to_owned(), instance)),
        );

        let other = instances
            .iter_mut()
            .find(|(name, _)| name == "other")
            .expect("unrelated extension must remain registered");
        let other_elapsed = assert_timeout_after(&mut other.1, Duration::from_millis(800));
        let lint_instance = instances
            .iter_mut()
            .find(|(name, _)| name == "lint")
            .expect("lint extension must remain registered");
        let lint_elapsed = assert_timeout_after(&mut lint_instance.1, Duration::from_secs(4));

        assert!(other_elapsed < Duration::from_secs(4));
        assert!(lint_elapsed > other_elapsed);
    }
}

#[cfg(test)]
mod fence_contract_tests {
    use super::*;
    use serde_json::json;

    struct SemanticFenceFixture {
        manifest: ExtensionManifest,
        fence_calls: Arc<std::sync::atomic::AtomicUsize>,
        search_calls: Arc<std::sync::atomic::AtomicUsize>,
        fail_fence: bool,
    }

    struct SemanticCatchUpFixture {
        config: TowerConfig,
        readiness: Arc<ReadinessController>,
        publisher: Arc<CommittedEventPublisher>,
        registry: Arc<RwLock<ExtensionRegistry>>,
        fence_calls: Arc<std::sync::atomic::AtomicUsize>,
        search_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::domain::extension_host::ExtensionInstance for SemanticFenceFixture {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn call_tool(
            &mut self,
            name: &str,
            _: serde_json::Value,
            _: &dyn crate::domain::CancellationSignal,
        ) -> Result<serde_json::Value, crate::domain::extension_host::ExtensionCallError> {
            match name {
                "_tower_catch_up_fence" if self.fail_fence => {
                    Err(ExtensionFault::Crashed { code: Some(1) }.into())
                }
                "_tower_catch_up_fence" => {
                    self.fence_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({"epoch": 1, "processed_events": 0, "ready": true}))
                }
                "search" => {
                    self.search_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({
                        "status": "unsupported",
                        "reason": "semantic context is disabled"
                    }))
                }
                other => Err(ExtensionFault::ProtocolError {
                    message: format!("unexpected semantic fixture tool {other}"),
                }
                .into()),
            }
        }

        fn deliver_event(&mut self, _: extension_protocol::Event) -> Result<(), ExtensionFault> {
            Ok(())
        }

        fn shutdown(&mut self) {}
    }

    fn semantic_fence_manifest() -> ExtensionManifest {
        toml::from_str(
            r#"
name = "semantic_context"
version = "0.1.0"
command = ["unused"]
activation = "eager"
[[tools]]
name = "search"
description = "semantic search"
schema_json = '{}'
[[tools]]
name = "_tower_catch_up_fence"
description = "private catch-up fence"
schema_json = '{}'
"#,
        )
        .expect("semantic test manifest is valid")
    }

    fn semantic_catch_up_fixture(fail_fence: bool) -> SemanticCatchUpFixture {
        let fence_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let search_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let publisher = Arc::new(CommittedEventPublisher::new(1));
        let (instance, delivery) = super::super::delivery::OrderedExtension::spawn(
            Box::new(SemanticFenceFixture {
                manifest: semantic_fence_manifest(),
                fence_calls: Arc::clone(&fence_calls),
                search_calls: Arc::clone(&search_calls),
                fail_fence,
            }),
            Arc::clone(&publisher),
            vec![],
            true,
        )
        .expect("spawn ordered semantic fixture");
        publisher
            .subscribe(ExtensionId::new("semantic_context"), delivery)
            .expect("subscribe semantic fixture");
        let mut registry = ExtensionRegistry::new();
        registry
            .register(instance)
            .expect("register semantic fixture");
        let registry = Arc::new(RwLock::new(registry));
        let readiness = Arc::new(ReadinessController::new(1));
        readiness
            .transition_capability(CapabilityDependency::Workspace, CapabilityReadiness::Ready)
            .expect("workspace is ready before extension catch-up");
        let config = TowerConfig::default();
        register_extension_readiness(&config, &readiness, &registry, &publisher)
            .expect("semantic fixture enters preparation");
        SemanticCatchUpFixture {
            config,
            readiness,
            publisher,
            registry,
            fence_calls,
            search_calls,
        }
    }

    #[test]
    fn semantic_context_readiness_waits_for_successful_catch_up() {
        let fixture = semantic_catch_up_fixture(false);
        let extension_id = ExtensionId::new("semantic_context");
        assert!(matches!(
            fixture.readiness.snapshot().semantic_context,
            CapabilityReadiness::Preparing {
                phase: StartupPhase::CapabilitiesCatchingUp
            }
        ));
        let policy = Arc::new(extension_dependency_policy(&fixture.config));
        let mut merged = crate::adapters::mcp::extension_merged_registry::ExtensionMergedRegistry::with_readiness(
            Arc::new(RwLock::new(EngineState::new(
                ProjectWorkspace::new(),
                InvertedIndex::new(),
                Box::new(crate::adapters::InMemoryStorage::new()),
                Box::new(crate::adapters::InMemoryFs::new()),
            ))),
            Arc::clone(&fixture.registry),
            Arc::new(RenameCoordinator::default()),
            Arc::clone(&fixture.readiness),
            policy,
            Some(Duration::ZERO),
        );
        use crate::adapters::mcp::registry::ToolRegistry as _;
        let pending = merged
            .call(
                "tower_semantic_context_search",
                json!({"query":"needle"}),
                &crate::domain::NeverCancelled,
            )
            .expect_err("merged gate must not dispatch before catch-up completes");
        let crate::adapters::mcp::ToolError::Application {
            code,
            message,
            data,
        } = pending
        else {
            panic!("preparing semantic retrieval must return an application error");
        };
        assert_eq!(code, -32_004);
        assert_eq!(message, "capability initialization is still in progress");
        assert_eq!(
            data,
            Some(json!({
                "dependency":"semantic_context",
                "phase":"capabilities_catching_up",
                "wait_expired":true
            }))
        );
        assert_eq!(fixture.search_calls.load(Ordering::SeqCst), 0);

        let cancellation = PreparationCancellation {
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        assert!(
            drive_extension_catch_up(
                &fixture.config,
                &fixture.readiness,
                &fixture.publisher,
                &fixture.registry,
                &cancellation,
                &StartupInstrumentation::new(),
            )
            .expect("catch-up coordinator succeeds")
        );
        assert_eq!(fixture.fence_calls.load(Ordering::SeqCst), 1);
        assert!(matches!(
            fixture.readiness.snapshot().semantic_context,
            CapabilityReadiness::Ready
        ));
        let result = merged
            .call(
                "tower_semantic_context_search",
                json!({"query":"needle"}),
                &crate::domain::NeverCancelled,
            )
            .expect("real catch-up admits the merged semantic tool");
        assert_eq!(
            result,
            json!({"status":"unsupported","reason":"semantic context is disabled"})
        );
        assert_eq!(fixture.search_calls.load(Ordering::SeqCst), 1);

        let failed_fixture = semantic_catch_up_fixture(true);
        assert!(
            !drive_extension_catch_up(
                &failed_fixture.config,
                &failed_fixture.readiness,
                &failed_fixture.publisher,
                &failed_fixture.registry,
                &cancellation,
                &StartupInstrumentation::new(),
            )
            .expect("failed fence is recorded rather than panicking")
        );
        assert!(matches!(
            failed_fixture.readiness.snapshot().semantic_context,
            CapabilityReadiness::Failed { .. }
        ));
        let failed_policy = Arc::new(extension_dependency_policy(&failed_fixture.config));
        let mut failed_merged = crate::adapters::mcp::extension_merged_registry::ExtensionMergedRegistry::with_readiness(
            Arc::new(RwLock::new(EngineState::new(
                ProjectWorkspace::new(),
                InvertedIndex::new(),
                Box::new(crate::adapters::InMemoryStorage::new()),
                Box::new(crate::adapters::InMemoryFs::new()),
            ))),
            Arc::clone(&failed_fixture.registry),
            Arc::new(RenameCoordinator::default()),
            Arc::clone(&failed_fixture.readiness),
            failed_policy,
            Some(Duration::ZERO),
        );
        let failure = failed_merged
            .call(
                "tower_semantic_context_search",
                json!({"query":"needle"}),
                &crate::domain::NeverCancelled,
            )
            .expect_err("failed catch-up must remain blocked by the merged gate");
        let crate::adapters::mcp::ToolError::Application {
            code,
            message,
            data,
        } = failure
        else {
            panic!("failed semantic readiness must return an application error");
        };
        assert_eq!(code, -32_005);
        assert_eq!(message, "capability initialization failed");
        assert_eq!(
            data,
            Some(json!({
                "dependency":"semantic_context",
                "failure_class":"extension_crash"
            }))
        );
        assert_eq!(failed_fixture.search_calls.load(Ordering::SeqCst), 0);
        assert_eq!(extension_id.as_str(), "semantic_context");
    }

    #[test]
    fn production_fence_errors_preserve_typed_cause_identity_and_fixed_class() {
        let id = ExtensionId::new("configured");
        let unsupported = classify_runtime_fence(
            &id,
            Err(InvokeError::ToolNotFound("private backend text".into())),
            1,
            false,
        )
        .unwrap_err();
        assert!(matches!(
            unsupported.error,
            CatchUpError::FenceUnsupported { .. }
        ));
        let mismatch = classify_runtime_fence(
            &id,
            Ok(json!({"epoch":9,"processed_events":1,"ready":true})),
            1,
            false,
        )
        .unwrap_err();
        assert!(matches!(mismatch.error, CatchUpError::FenceMismatch { .. }));
        let timeout = classify_runtime_fence(
            &id,
            Err(InvokeError::Fault(ExtensionFault::Timeout {
                detail: extension_protocol::TimeoutDetail {
                    operation: "catch_up".into(),
                    layer: "daemon".into(),
                    budget_ms: 0,
                },
            })),
            1,
            false,
        )
        .unwrap_err();
        assert!(matches!(timeout.error, CatchUpError::DeliveryFailed { .. }));
        assert_eq!(timeout.failure_class, StartupFailureClass::ExtensionTimeout);
        for failure in [unsupported, mismatch, timeout] {
            assert_eq!(failure.extension_id, id);
            assert!(!format!("{failure:?}").contains("private backend"));
        }
    }

    #[test]
    fn unknown_readiness_controls_fail_the_owning_family_registration() {
        struct Initialized(extension_protocol::ExtensionManifest);
        impl crate::domain::extension_host::ExtensionInstance for Initialized {
            fn manifest(&self) -> &extension_protocol::ExtensionManifest {
                &self.0
            }
            fn call_tool(
                &mut self,
                _: &str,
                _: serde_json::Value,
                _: &dyn crate::domain::CancellationSignal,
            ) -> Result<serde_json::Value, crate::domain::extension_host::ExtensionCallError>
            {
                panic!("registration must not invoke tools")
            }
            fn deliver_event(
                &mut self,
                _: extension_protocol::Event,
            ) -> Result<(), extension_protocol::ExtensionFault> {
                Ok(())
            }
            fn shutdown(&mut self) {}
        }
        for (control, valid, empty) in [
            ("probe", true, false),
            ("undeclared", false, false),
            ("probe", false, true),
        ] {
            let mut manifest = toml::from_str::<extension_protocol::ExtensionManifest>(
                r#"
name = "configured"
version = "0.1.0"
command = ["unused"]
activation = "eager"
[[tools]]
name = "probe"
description = "initialized control"
schema_json = '{}'
"#,
            )
            .unwrap();
            if empty {
                manifest.tools.clear();
            }
            let publisher = Arc::new(CommittedEventPublisher::new(1));
            let (instance, delivery) = super::super::delivery::OrderedExtension::spawn(
                Box::new(Initialized(manifest)),
                Arc::clone(&publisher),
                vec![],
                true,
            )
            .unwrap();
            publisher
                .subscribe(ExtensionId::new("configured"), delivery)
                .unwrap();
            let mut registry = ExtensionRegistry::new();
            registry.register(instance).unwrap();
            let registry = Arc::new(RwLock::new(registry));
            let mut config = TowerConfig::default();
            config.extensions.readiness.insert(
                "configured".into(),
                crate::adapters::config::ReadinessFamily::Ast,
            );
            config
                .extensions
                .readiness_controls
                .insert("configured".into(), vec![control.into()]);
            let readiness = ReadinessController::new(1);
            readiness
                .transition_capability(CapabilityDependency::Workspace, CapabilityReadiness::Ready)
                .unwrap();
            register_extension_readiness(&config, &readiness, &registry, &publisher).unwrap();
            let snapshot = readiness.snapshot();
            let member = snapshot
                .extensions
                .iter()
                .find(|e| e.extension_id.as_str() == "configured")
                .unwrap();
            if valid {
                assert!(matches!(
                    member.readiness,
                    CapabilityReadiness::Preparing { .. }
                ));
            } else {
                assert_eq!(
                    member.readiness,
                    CapabilityReadiness::Failed {
                        failure_class: StartupFailureClass::ExtensionProtocol
                    }
                );
            }
        }
    }

    #[test]
    fn actual_hostcall_edits_share_the_commit_journal_and_reject_stale_versions() {
        use crate::adapters::mcp::native_tools::NativeToolRegistry;
        use crate::adapters::mcp::registry::ToolRegistry;
        use crate::adapters::{InMemoryFs, InMemoryStorage};
        let publisher = Arc::new(CommittedEventPublisher::new(12));
        let mut engine = EngineState::new(
            ProjectWorkspace::new(),
            InvertedIndex::new(),
            Box::new(InMemoryStorage::new()),
            Box::new(InMemoryFs::new()),
        );
        engine.publication = Some(Arc::clone(&publisher));
        let state = Arc::new(RwLock::new(engine));
        let mut native = NativeToolRegistry::new(Arc::clone(&state));
        native
            .call(
                "tower_create_file",
                json!({"path":"host.rs","content":"before"}),
                &crate::domain::NeverCancelled,
            )
            .unwrap();
        let (mut extension, delivery) = {
            let _commit = publisher.commit_lock();
            let (extension, delivery) = super::super::delivery::OrderedExtension::spawn(
                Box::new(super::super::delivery::tests::Recorder::new(false)),
                Arc::clone(&publisher),
                Vec::new(),
                true,
            )
            .unwrap();
            publisher
                .subscribe(ExtensionId::new("recorder"), Arc::clone(&delivery))
                .unwrap();
            (extension, delivery)
        };
        let host = EngineApplyEditsHost::new(state);
        let request = |base_hash| WorkspaceApplyEditsRequest {
            edits: vec![crate::ports::inbound::WorkspaceEditSpan {
                path: crate::domain::RelativePath::new("host.rs"),
                start_byte: 0,
                end_byte: 6,
                replacement: "after".into(),
                base_hash: Some(base_hash),
            }],
            dry_run: Some(false),
        };
        let hash = crate::domain::mutation::compute_content_version(b"before");
        assert_eq!(
            host.apply_batch_edits(request(hash.clone()))
                .unwrap()
                .files_changed,
            1
        );
        assert_eq!(
            host.apply_batch_edits(request(hash)).unwrap().files_changed,
            0
        );
        let target = {
            let _commit = publisher.commit_lock();
            delivery.cut()
        };
        assert_eq!(target.recv_timeout(Duration::from_secs(2)).unwrap(), Ok(1));
        assert_eq!(publisher.capture_cut().unwrap().sequence, 2);
        assert_eq!(
            extension
                .call_tool("query", json!({}), &crate::domain::NeverCancelled)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
        extension.shutdown();
    }

    #[test]
    fn actual_mcp_watcher_and_hostcall_commits_reach_one_fifo_delivery_owner() {
        use crate::adapters::mcp::native_tools::NativeToolRegistry;
        use crate::adapters::mcp::registry::ToolRegistry;
        use crate::adapters::watcher::{EventProcessor, WatchEvent};
        use crate::ports::NoOpExtensionHost;
        let root = tempfile::tempdir().unwrap();
        let (storage, workspace, index) = open_storage(root.path()).unwrap();
        let watcher_storage = storage.try_clone();
        let publisher = Arc::new(CommittedEventPublisher::new(13));
        let mut engine = EngineState::new(
            workspace,
            index,
            Box::new(storage),
            Box::new(RealFs::new(root.path())),
        );
        engine.publication = Some(Arc::clone(&publisher));
        let state = Arc::new(RwLock::new(engine));
        let mut watcher = EventProcessor::new(
            root.path().to_path_buf(),
            state.read().unwrap().workspace_arc(),
            state.read().unwrap().index_arc(),
            Box::new(watcher_storage),
            Box::new(NoOpExtensionHost),
        )
        .with_publication(Some(Arc::clone(&publisher)));
        let (mut extension, delivery) = {
            let _commit = publisher.commit_lock();
            let (extension, delivery) = super::super::delivery::OrderedExtension::spawn(
                Box::new(super::super::delivery::tests::Recorder::new(false)),
                Arc::clone(&publisher),
                Vec::new(),
                true,
            )
            .unwrap();
            publisher
                .subscribe(ExtensionId::new("recorder"), Arc::clone(&delivery))
                .unwrap();
            (extension, delivery)
        };
        let mut native = NativeToolRegistry::new(Arc::clone(&state));
        native
            .call(
                "tower_create_file",
                json!({"path":"mcp.rs","content":"first"}),
                &crate::domain::NeverCancelled,
            )
            .unwrap();
        std::fs::write(root.path().join("watcher.rs"), "watcher").unwrap();
        watcher
            .process_event(WatchEvent::Create(root.path().join("watcher.rs")))
            .unwrap();
        let host = EngineApplyEditsHost::new(Arc::clone(&state));
        let result = host
            .apply_batch_edits(WorkspaceApplyEditsRequest {
                edits: vec![crate::ports::inbound::WorkspaceEditSpan {
                    path: crate::domain::RelativePath::new("mcp.rs"),
                    start_byte: 0,
                    end_byte: 5,
                    replacement: "hostcall".into(),
                    base_hash: Some(crate::domain::mutation::compute_content_version(b"first")),
                }],
                dry_run: Some(false),
            })
            .unwrap();
        assert_eq!(result.files_changed, 1);
        native
            .call("tower_reindex", json!({}), &crate::domain::NeverCancelled)
            .unwrap();
        native
            .call(
                "tower_delete_file",
                json!({"path":"watcher.rs"}),
                &crate::domain::NeverCancelled,
            )
            .unwrap();
        let target = {
            let _commit = publisher.commit_lock();
            delivery.cut()
        };
        assert_eq!(target.recv_timeout(Duration::from_secs(2)).unwrap(), Ok(5));
        let events = extension
            .call_tool("query", json!({}), &crate::domain::NeverCancelled)
            .unwrap();
        let paths: Vec<_> = events
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["path"].as_str().unwrap())
            .collect();
        // Reindex refreshes mcp.rs' filesystem metadata after the HostCall.
        assert_eq!(
            paths,
            ["mcp.rs", "watcher.rs", "mcp.rs", "mcp.rs", "watcher.rs"]
        );
        assert_eq!(events[4]["type"], "FileDeleted");
        extension.shutdown();
    }

    #[test]
    fn pending_fence_expiry_is_timeout_and_malformed_evidence_is_protocol_failure() {
        let pending = json!({"epoch":1,"processed_events":2,"ready":false});
        assert_eq!(
            classify_fence_response(Ok(pending.clone()), 3, false),
            Ok(false)
        );
        assert_eq!(
            classify_fence_response(Ok(pending), 3, true),
            Err(StartupFailureClass::ExtensionTimeout)
        );
        for response in [
            json!({"epoch":2,"processed_events":3,"ready":true}),
            json!({"epoch":1,"processed_events":4,"ready":true}),
            json!({"epoch":1,"processed_events":4,"ready":false}),
            json!({"ready":false}),
        ] {
            assert_eq!(
                classify_fence_response(Ok(response), 3, true),
                Err(StartupFailureClass::ExtensionProtocol)
            );
        }
        assert_eq!(
            classify_fence_response(
                Ok(json!({"epoch":1,"processed_events":3,"ready":true})),
                3,
                false
            ),
            Ok(true)
        );
    }

    #[test]
    fn catch_up_failures_preserve_timeout_crash_and_protocol_classes() {
        let timeout = InvokeError::Fault(ExtensionFault::Timeout {
            detail: extension_protocol::TimeoutDetail {
                operation: "catch_up".into(),
                layer: "daemon".into(),
                budget_ms: 0,
            },
        });
        let crashed = InvokeError::Fault(ExtensionFault::Crashed { code: Some(17) });
        assert_eq!(
            catch_up_failure_class(Some(&timeout)),
            StartupFailureClass::ExtensionTimeout
        );
        assert_eq!(
            catch_up_failure_class(Some(&crashed)),
            StartupFailureClass::ExtensionCrash
        );
        for error in [
            InvokeError::Fault(ExtensionFault::ProtocolError {
                message: "private".into(),
            }),
            InvokeError::Fault(ExtensionFault::Quarantined),
            InvokeError::ToolNotFound("private".into()),
            InvokeError::Application(crate::domain::extension_host::ExtensionApplicationError {
                code: -1,
                message: "private".into(),
                data: None,
            }),
        ] {
            assert_eq!(
                catch_up_failure_class(Some(&error)),
                StartupFailureClass::ExtensionProtocol
            );
        }
        assert_eq!(
            catch_up_failure_class(None),
            StartupFailureClass::ExtensionProtocol
        );
    }
}
