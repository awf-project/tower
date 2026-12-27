//! Extension supervisor — lazy respawn with exponential backoff (spec 24).
//!
//! `ExtensionSupervisor` wraps a [`SidecarHostAdapter`] and implements
//! [`ExtensionInstance`]. It owns the manifest + [`HostDeps`] + timeout config
//! needed to respawn a crashed or timed-out child.
//!
//! # Restart policy (spec 24 UN2)
//!
//! After a `Crashed` or `Timeout` fault the live instance is discarded. On the
//! **next** call the supervisor checks whether the backoff delay has elapsed:
//!   - If yes → respawn, clear the backoff state, attempt the call.
//!   - If no  → return the same fault kind immediately (without blocking).
//!
//! Backoff formula: `min(2^n · BASE_BACKOFF_MS ms, MAX_BACKOFF_MS ms)`.
//!
//! # Quarantine (spec 24 S1 / AC4)
//!
//! The domain registry (spec 22 `ExtensionRegistry`) tracks consecutive faults
//! and enforces the quarantine threshold. The supervisor itself does **not**
//! implement quarantine — it just respawns on next call as long as it is asked.
//! The registry stops calling it once it is quarantined.
//!
//! # Hexagonal boundary
//!
//! This module lives in `adapters/extension/`. It uses `std::process` (via
//! `SidecarHostAdapter::spawn`) and `std::time`. It must never be imported by
//! `domain/`.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use extension_protocol::{
    ExtensionFault, ExtensionManifest, InitResult, ProtocolError, TimeoutDetail,
};
use serde_json::Value;

use super::discovery::{
    ExtensionSourceCatalog, PinnedExecutable, ReloadMilestone, ReloadSourceError,
    record_reload_milestone,
};
use super::host_deps::HostDeps;
use super::sidecar::{PreparedSidecarControl, SidecarHostAdapter, SidecarSpawnError};
use crate::application::extension_reload::{
    ContractField, PreparedReloadCandidate, ReloadCandidatePort, ReloadReason,
};
use crate::domain::extension_host::{
    ExtensionBuildId, ExtensionCallError, ExtensionGeneration, ExtensionId,
    ExtensionProcessGeneration, ExtensionSlot, WeakExtensionSlot,
};
use crate::domain::{CancellationSignal, ExtensionInstance};

#[allow(dead_code)]
#[derive(PartialEq, thiserror::Error)]
#[error("reload candidate preparation failed")]
pub(crate) enum CandidatePreparationError {
    Spawn(ExtensionFault),
    Initialize(ExtensionFault),
    InitializeTimeout(TimeoutDetail),
    Exited,
    Protocol(ProtocolError),
    MutationDenied,
    Cleanup(ExtensionFault),
}

impl std::fmt::Debug for CandidatePreparationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let variant = match self {
            Self::Spawn(_) => "Spawn",
            Self::Initialize(_) => "Initialize",
            Self::InitializeTimeout(_) => "InitializeTimeout",
            Self::Exited => "Exited",
            Self::Protocol(_) => "Protocol",
            Self::MutationDenied => "MutationDenied",
            Self::Cleanup(_) => "Cleanup",
        };
        formatter.write_str(variant)
    }
}

impl From<SidecarSpawnError> for CandidatePreparationError {
    fn from(error: SidecarSpawnError) -> Self {
        match error {
            SidecarSpawnError::Spawn(fault) => Self::Spawn(fault),
            SidecarSpawnError::Initialize(fault) => Self::Initialize(fault),
            SidecarSpawnError::InitializeTimeout(detail) => Self::InitializeTimeout(detail),
            SidecarSpawnError::Protocol(error) => Self::Protocol(error),
            SidecarSpawnError::Exited => Self::Exited,
            SidecarSpawnError::MutationDenied => Self::MutationDenied,
        }
    }
}

#[allow(dead_code)]
fn preparation_reason(error: CandidatePreparationError) -> ReloadReason {
    match error {
        CandidatePreparationError::Spawn(_) => ReloadReason::CandidateCrashed,
        CandidatePreparationError::Initialize(_) | CandidatePreparationError::Protocol(_) => {
            ReloadReason::CandidateInitializeFailed
        }
        CandidatePreparationError::InitializeTimeout(_) => {
            ReloadReason::CandidateInitializeTimedOut
        }
        CandidatePreparationError::Exited => ReloadReason::CandidateExited,
        CandidatePreparationError::MutationDenied => ReloadReason::MutationDenied,
        CandidatePreparationError::Cleanup(_) => ReloadReason::CleanupFailed,
    }
}

#[allow(dead_code)]
fn reload_source_reason(error: ReloadSourceError) -> ReloadReason {
    match error {
        ReloadSourceError::UnknownExtension => ReloadReason::UnknownExtension,
        ReloadSourceError::Disabled => ReloadReason::Disabled,
        ReloadSourceError::IdentityChanged => {
            ReloadReason::ContractMismatch(ContractField::Identity)
        }
        ReloadSourceError::SourceUnreadable { .. }
        | ReloadSourceError::ManifestInvalid { .. }
        | ReloadSourceError::CommandResolutionFailed { .. }
        | ReloadSourceError::ExecutableUnreadable { .. }
        | ReloadSourceError::SnapshotIo { .. }
        | ReloadSourceError::SnapshotPublish { .. } => ReloadReason::CandidateInitializeFailed,
    }
}

#[allow(dead_code)]
pub(crate) struct SidecarReloadCandidateAdapter {
    sources: Arc<dyn ReloadSourceProvider>,
    staging_dir: PathBuf,
    preparer: Arc<dyn ReloadCandidatePreparer>,
}

#[allow(dead_code)]
pub(crate) trait ReloadSourceProvider: Send + Sync {
    fn reload_source(
        &self,
        extension_id: &ExtensionId,
        staging_dir: &std::path::Path,
    ) -> Result<(ExtensionManifest, PinnedExecutable), ReloadSourceError>;
}

impl ReloadSourceProvider for ExtensionSourceCatalog {
    fn reload_source(
        &self,
        extension_id: &ExtensionId,
        staging_dir: &std::path::Path,
    ) -> Result<(ExtensionManifest, PinnedExecutable), ReloadSourceError> {
        ExtensionSourceCatalog::reload_source(self, extension_id, staging_dir)
    }
}

#[allow(dead_code)]
pub(crate) trait ReloadCandidatePreparer: Send + Sync {
    fn prepare_candidate(
        &self,
        manifest: ExtensionManifest,
        pinned: PinnedExecutable,
        generation: ExtensionProcessGeneration,
        deadline: Instant,
        cancellation: &dyn CancellationSignal,
    ) -> Result<SidecarPreparedReloadCandidate, CandidatePreparationError>;
}

#[allow(dead_code)]
struct SupervisedCandidatePreparer {
    deps: HostDeps,
    request_timeout: Option<Duration>,
    extension_config: Option<Value>,
}

impl ReloadCandidatePreparer for SupervisedCandidatePreparer {
    fn prepare_candidate(
        &self,
        manifest: ExtensionManifest,
        pinned: PinnedExecutable,
        generation: ExtensionProcessGeneration,
        deadline: Instant,
        cancellation: &dyn CancellationSignal,
    ) -> Result<SidecarPreparedReloadCandidate, CandidatePreparationError> {
        ExtensionSupervisor::new(
            manifest.clone(),
            self.deps.clone(),
            self.request_timeout,
            self.extension_config.clone(),
        )
        .prepare_reload_candidate(manifest, pinned, generation, deadline, cancellation)
    }
}

#[allow(dead_code)]
impl SidecarReloadCandidateAdapter {
    pub(crate) fn new<T>(
        sources: Arc<ExtensionSourceCatalog>,
        staging_dir: PathBuf,
        deps: HostDeps,
        request_timeout: T,
        extension_config: Option<Value>,
    ) -> Self
    where
        T: Into<Option<Duration>>,
    {
        Self {
            sources,
            staging_dir,
            preparer: Arc::new(SupervisedCandidatePreparer {
                deps,
                request_timeout: request_timeout.into(),
                extension_config,
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_ports(
        sources: Arc<dyn ReloadSourceProvider>,
        staging_dir: PathBuf,
        preparer: Arc<dyn ReloadCandidatePreparer>,
    ) -> Self {
        Self {
            sources,
            staging_dir,
            preparer,
        }
    }
}

impl ReloadCandidatePort for SidecarReloadCandidateAdapter {
    fn prepare(
        &self,
        extension_id: &ExtensionId,
        generation: ExtensionProcessGeneration,
        initialize_deadline: Instant,
        cancellation: &dyn CancellationSignal,
    ) -> Result<Box<dyn PreparedReloadCandidate>, ReloadReason> {
        let (manifest, pinned) = self
            .sources
            .reload_source(extension_id, &self.staging_dir)
            .map_err(reload_source_reason)?;
        self.preparer
            .prepare_candidate(
                manifest,
                pinned,
                generation,
                initialize_deadline,
                cancellation,
            )
            .map(|candidate| Box::new(candidate) as Box<dyn PreparedReloadCandidate>)
            .map_err(preparation_reason)
    }

    fn retire(
        &self,
        generation: ExtensionGeneration,
        cleanup_deadline: Instant,
    ) -> Result<(), ReloadReason> {
        generation
            .shutdown_until(cleanup_deadline)
            .map_err(|_| ReloadReason::CleanupFailed)
    }
}

#[allow(dead_code)]
pub(crate) struct SidecarPreparedReloadCandidate {
    manifest: ExtensionManifest,
    initialized: InitResult,
    generation: ExtensionGeneration,
    control: PreparedSidecarControl,
}

#[cfg(test)]
impl SidecarPreparedReloadCandidate {
    pub(crate) fn control(&self) -> PreparedSidecarControl {
        self.control.clone()
    }
}

impl PreparedReloadCandidate for SidecarPreparedReloadCandidate {
    fn contract_source(&self) -> (&ExtensionManifest, &InitResult) {
        (&self.manifest, &self.initialized)
    }

    fn build_id(&self) -> &ExtensionBuildId {
        self.generation.build_id()
    }

    fn generation(&self) -> ExtensionProcessGeneration {
        self.generation.generation()
    }

    fn routing_instance(&self) -> Arc<std::sync::Mutex<Box<dyn ExtensionInstance>>> {
        self.generation.routing_instance()
    }

    fn is_alive(&mut self) -> bool {
        self.control.is_alive()
    }

    fn into_generation(self: Box<Self>) -> ExtensionGeneration {
        self.generation
    }

    fn cleanup(self: Box<Self>, cleanup_deadline: Instant) -> Result<(), ReloadReason> {
        self.generation
            .shutdown_until(cleanup_deadline)
            .map_err(|_| ReloadReason::CleanupFailed)
    }
}

// ── Backoff constants ─────────────────────────────────────────────────────────

/// Base backoff for the first respawn attempt after a fault.
const BASE_BACKOFF: Duration = Duration::from_millis(100);

/// Maximum backoff cap (prevents unbounded growth).
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Compute the nth backoff duration: `min(2^n · BASE_BACKOFF, MAX_BACKOFF)`.
fn backoff_for_attempt(n: u32) -> Duration {
    // 2^n · BASE_BACKOFF, saturating at MAX_BACKOFF.
    // Use checked_shl to avoid overflow for large n; fall back to MAX_BACKOFF.
    let factor: u128 = 1u128.checked_shl(n).unwrap_or(u128::MAX);
    let ms = BASE_BACKOFF
        .as_millis()
        .saturating_mul(factor)
        .min(MAX_BACKOFF.as_millis());
    Duration::from_millis(ms as u64)
}

// ── RespawnState ──────────────────────────────────────────────────────────────

/// Respawn readiness state.
#[derive(Debug)]
enum RespawnState {
    /// No pending backoff — the supervisor will try to spawn/call immediately.
    Ready,
    /// A fault occurred; waiting until `ready_at` before retrying.
    Backoff {
        /// Earliest instant at which a respawn attempt is allowed.
        ready_at: Instant,
    },
}

// ── ExtensionSupervisor ───────────────────────────────────────────────────────

/// Wraps a [`SidecarHostAdapter`] with lazy-respawn and exponential-backoff
/// supervision (spec 24).
///
/// # Lifecycle
///
/// 1. First call → `SidecarHostAdapter::spawn`.
/// 2. Fault (`Timeout` / `Crashed`) → drop instance, enter backoff.
/// 3. Next call after backoff → respawn, reset backoff on success.
/// 4. Quarantine (decided externally by the registry) → supervisor keeps
///    offering to respawn; the registry simply stops calling it.
///
/// # Fault propagation
///
/// - `Timeout` and `Crashed` are re-emitted to the caller. The registry counts
///   crashes, but configured timeout expiry is not a quarantine strike.
/// - `ProtocolError` is re-emitted as-is (counts as a fault in the registry).
/// - `Quarantined` is never generated here; that is the registry's decision.
///
/// # Examples
///
/// ```rust,no_run
/// use std::sync::{Arc, Mutex};
/// use std::time::Duration;
/// use core_engine::adapters::extension::supervisor::ExtensionSupervisor;
/// use core_engine::adapters::extension::HostDeps;
/// use core_engine::adapters::{InMemoryAstIndex, InMemoryFs};
/// use core_engine::adapters::formatter::NoOpFormatQueue;
/// use extension_protocol::{ExtensionManifest, ReloadPolicy};
/// use extension_protocol::manifest::{Activation, CapabilitiesSection, EventsSection};
///
/// let manifest = ExtensionManifest {
///     name: "example".to_owned(),
///     version: "0.1.0".to_owned(),
///     command: vec!["/usr/bin/my-ext".to_owned()],
///     activation: Activation::Lazy,
///     reload: ReloadPolicy::Unsupported,
///     tools: vec![],
///     events: EventsSection::default(),
///     capabilities: CapabilitiesSection::default(),
/// };
/// let deps = HostDeps {
///     fs: Arc::new(Mutex::new(InMemoryFs::new())),
///     ast_index: Arc::new(InMemoryAstIndex::new()),
///     format_queue: Arc::new(NoOpFormatQueue),
///     apply_edits: Arc::new(core_engine::adapters::extension::host_deps::UnsupportedApplyEditsHost),
///     push_tx: None,
///     agent_memory_storage: None,
///     agent_memory_namespace: None,
/// };
/// let _supervisor = ExtensionSupervisor::new(manifest, deps, Duration::from_secs(30), None);
/// ```
pub struct ExtensionSupervisor {
    /// The extension manifest (immutable for lifetime of this supervisor).
    manifest: ExtensionManifest,
    /// Port dependencies — cloned for each respawn attempt.
    deps: HostDeps,
    /// Per-request wall-clock deadline forwarded to the adapter.
    request_timeout: Option<Duration>,
    /// Optional host-provided configuration sent during extension initialize.
    extension_config: Option<Value>,
    /// Live adapter instance, `None` when the child has crashed/timed-out.
    instance: Option<Box<dyn ExtensionInstance>>,
    /// Current respawn readiness.
    respawn_state: RespawnState,
    /// Monotonically increasing count of consecutive faults (for backoff).
    consecutive_faults: u32,
    /// Reload generations publish supervisor restarts through their owning slot.
    reload_supervision: Arc<std::sync::Mutex<Option<ReloadSupervision>>>,
    /// Host-owned immutable executable snapshot retained across every restart.
    pinned_executable: Option<Arc<PinnedExecutable>>,
}

#[derive(Clone)]
struct ReloadSupervision {
    slot: WeakExtensionSlot,
    build_id: ExtensionBuildId,
    generation: ExtensionProcessGeneration,
}

impl std::fmt::Debug for ExtensionSupervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtensionSupervisor")
            .field("name", &self.manifest.name)
            .field("has_instance", &self.instance.is_some())
            .field("consecutive_faults", &self.consecutive_faults)
            .finish_non_exhaustive()
    }
}

impl ExtensionSupervisor {
    /// Create a new supervisor. The child is **not** spawned yet — spawning is
    /// lazy: the first `call_tool` or `deliver_event` triggers it.
    #[must_use]
    pub fn new<T>(
        mut manifest: ExtensionManifest,
        deps: HostDeps,
        request_timeout: T,
        extension_config: Option<Value>,
    ) -> Self
    where
        T: Into<Option<Duration>>,
    {
        let rr_enabled = extension_config
            .as_ref()
            .and_then(|config| config.pointer("/record/backend"))
            .and_then(Value::as_str)
            == Some("rr");
        super::discovery::filter_debug_tools(&mut manifest, rr_enabled);
        Self {
            manifest,
            deps,
            request_timeout: request_timeout.into(),
            extension_config,
            instance: None,
            respawn_state: RespawnState::Ready,
            consecutive_faults: 0,
            reload_supervision: Arc::new(std::sync::Mutex::new(None)),
            pinned_executable: None,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn new_pinned<T>(
        manifest: ExtensionManifest,
        deps: HostDeps,
        request_timeout: T,
        extension_config: Option<Value>,
        pinned_executable: PinnedExecutable,
    ) -> Self
    where
        T: Into<Option<Duration>>,
    {
        let mut supervisor = Self::new(manifest, deps, request_timeout, extension_config);
        supervisor.pinned_executable = Some(Arc::new(pinned_executable));
        supervisor
    }

    pub(crate) fn new_pinned_active<T>(
        manifest: ExtensionManifest,
        deps: HostDeps,
        request_timeout: T,
        extension_config: Option<Value>,
        pinned_executable: PinnedExecutable,
    ) -> Result<Self, ExtensionFault>
    where
        T: Into<Option<Duration>>,
    {
        let mut supervisor = Self::new_pinned(
            manifest,
            deps,
            request_timeout,
            extension_config,
            pinned_executable,
        );
        supervisor.ensure_instance()?;
        Ok(supervisor)
    }

    #[allow(dead_code)]
    pub(crate) fn prepare_reload_candidate(
        &self,
        manifest: ExtensionManifest,
        pinned_executable: PinnedExecutable,
        generation: ExtensionProcessGeneration,
        deadline: Instant,
        cancellation: &dyn CancellationSignal,
    ) -> Result<SidecarPreparedReloadCandidate, CandidatePreparationError> {
        let now = Instant::now();
        if now >= deadline {
            return Err(CandidatePreparationError::InitializeTimeout(
                TimeoutDetail {
                    operation: "initialize".to_owned(),
                    layer: "host".to_owned(),
                    budget_ms: 0,
                },
            ));
        }

        let pinned_executable = Arc::new(pinned_executable);
        let build_id = pinned_executable.build_id().clone();
        let request_timeout = deadline.duration_since(now);
        record_reload_milestone(ReloadMilestone::Spawn).map_err(|_| {
            CandidatePreparationError::Initialize(ExtensionFault::ProtocolError {
                message: "reload milestone recorder failed".to_owned(),
            })
        })?;
        let (instance, control) = SidecarHostAdapter::spawn_pre_activation(
            manifest.clone(),
            self.clone_deps(),
            request_timeout,
            self.extension_config.clone(),
            Arc::clone(&pinned_executable),
            cancellation,
        )
        .map_err(CandidatePreparationError::from)?;
        let (_, initialized) = instance.initialized_contract_source().ok_or_else(|| {
            CandidatePreparationError::Initialize(ExtensionFault::ProtocolError {
                message: "initialized contract source unavailable".to_owned(),
            })
        })?;
        let mut supervisor = Self::new(
            manifest.clone(),
            self.clone_deps(),
            self.request_timeout,
            self.extension_config.clone(),
        );
        supervisor.pinned_executable = Some(pinned_executable);
        supervisor.instance = Some(instance);
        let reload_supervision = Arc::clone(&supervisor.reload_supervision);
        let activation_control = control.clone();
        let activation_build = build_id.clone();
        let activation_generation = generation;
        let generation = ExtensionGeneration::new(Box::new(supervisor), build_id, generation)
            .with_activation(Arc::new(move |slot| {
                *reload_supervision
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner()) = Some(ReloadSupervision {
                    slot,
                    build_id: activation_build.clone(),
                    generation: activation_generation,
                });
                activation_control.activate();
            }));
        Ok(SidecarPreparedReloadCandidate {
            manifest,
            initialized,
            generation,
            control,
        })
    }

    #[allow(dead_code)]
    pub(crate) fn retire_generation(
        &self,
        generation: ExtensionGeneration,
        deadline: Instant,
    ) -> Result<(), CandidatePreparationError> {
        generation
            .shutdown_until(deadline)
            .map_err(CandidatePreparationError::Cleanup)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn with_reload_supervision(
        self,
        slot: Arc<ExtensionSlot>,
        build_id: ExtensionBuildId,
        generation: ExtensionProcessGeneration,
    ) -> Self {
        *self
            .reload_supervision
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(ReloadSupervision {
            slot: slot.downgrade(),
            build_id,
            generation,
        });
        self
    }

    pub(crate) fn reload_activation(
        &self,
        build_id: ExtensionBuildId,
        generation: ExtensionProcessGeneration,
    ) -> Arc<dyn Fn(WeakExtensionSlot) + Send + Sync> {
        let reload_supervision = Arc::clone(&self.reload_supervision);
        Arc::new(move |slot| {
            *reload_supervision
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = Some(ReloadSupervision {
                slot,
                build_id: build_id.clone(),
                generation,
            });
        })
    }

    /// Ensure a live instance is available, respawning if necessary.
    ///
    /// Returns `Err(ExtensionFault::Crashed)` if the backoff delay has not yet
    /// elapsed, or `Err(ExtensionFault::ProtocolError)` if the spawn itself
    /// fails.
    fn ensure_instance(&mut self) -> Result<(), ExtensionFault> {
        if self.instance.is_some() {
            return Ok(());
        }

        // Check backoff.
        match &self.respawn_state {
            RespawnState::Backoff { ready_at, .. } => {
                if Instant::now() < *ready_at {
                    // Backoff not elapsed — report Crashed so the registry
                    // counts the fault; we do NOT block the caller.
                    return Err(ExtensionFault::Crashed { code: None });
                }
            }
            RespawnState::Ready => {}
        }

        // Attempt a spawn.
        let spawn_result = if let Some(pinned) = &self.pinned_executable {
            SidecarHostAdapter::spawn_pinned(
                self.manifest.clone(),
                self.clone_deps(),
                self.request_timeout,
                self.extension_config.clone(),
                Arc::clone(pinned),
            )
        } else {
            SidecarHostAdapter::spawn(
                self.manifest.clone(),
                self.clone_deps(),
                self.request_timeout,
                self.extension_config.clone(),
            )
        };
        match spawn_result {
            Ok(instance) => {
                self.instance = Some(instance);
                self.respawn_state = RespawnState::Ready;
                self.consecutive_faults = 0;
                Ok(())
            }
            Err(fault) => {
                self.record_fault();
                Err(fault)
            }
        }
    }

    /// Record a fault, drop the instance, and schedule the next backoff window.
    fn record_fault(&mut self) {
        // Dropping Child alone does not reap it or join the protocol reader.
        self.shutdown();
        self.consecutive_faults = self.consecutive_faults.saturating_add(1);
        let delay = backoff_for_attempt(self.consecutive_faults.saturating_sub(1));
        self.respawn_state = RespawnState::Backoff {
            ready_at: Instant::now() + delay,
        };
    }

    /// Reset fault state after a successful call.
    fn record_success(&mut self) {
        self.consecutive_faults = 0;
        self.respawn_state = RespawnState::Ready;
    }

    /// Clone the `HostDeps` — cheap because all fields are `Arc`; `push_tx` is cloned too.
    fn clone_deps(&self) -> HostDeps {
        HostDeps {
            fs: std::sync::Arc::clone(&self.deps.fs),
            ast_index: std::sync::Arc::clone(&self.deps.ast_index),
            format_queue: std::sync::Arc::clone(&self.deps.format_queue),
            apply_edits: std::sync::Arc::clone(&self.deps.apply_edits),
            push_tx: self.deps.push_tx.clone(),
            agent_memory_storage: self.deps.agent_memory_storage.clone(),
            agent_memory_namespace: self.deps.agent_memory_namespace.clone(),
        }
    }

    fn publish_supervised_generation(&mut self) {
        let Some(supervision) = self
            .reload_supervision
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
        else {
            return;
        };
        let Some(slot) = supervision.slot.upgrade() else {
            return;
        };
        let Some(next_value) = supervision.generation.get().checked_add(1) else {
            return;
        };
        let next_generation = ExtensionProcessGeneration::new(next_value);
        let current = slot.current_generation();
        if current.build_id() != &supervision.build_id {
            return;
        }
        let replacement = current.with_process_generation(next_generation);
        if slot
            .supervise_generation(supervision.generation, replacement)
            .is_ok()
        {
            let mut configured = self
                .reload_supervision
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if let Some(configured) = configured.as_mut()
                && configured.generation == supervision.generation
            {
                configured.generation = next_generation;
            }
            self.consecutive_faults = 0;
            self.respawn_state = RespawnState::Ready;
        }
    }
}

impl ExtensionInstance for ExtensionSupervisor {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn initialized_contract_source(&self) -> Option<(ExtensionManifest, InitResult)> {
        self.instance
            .as_ref()
            .and_then(|instance| instance.initialized_contract_source())
    }

    fn call_tool(
        &mut self,
        name: &str,
        params: Value,
        cancellation: &dyn crate::domain::CancellationSignal,
    ) -> Result<Value, ExtensionCallError> {
        if cancellation.is_cancelled() {
            return Err(ExtensionCallError::Cancelled);
        }
        if let Err(fault) = self.ensure_instance() {
            self.publish_supervised_generation();
            return Err(ExtensionCallError::Fault(fault));
        }

        let result = self
            .instance
            .as_mut()
            .expect("ensure_instance succeeded")
            .call_tool(name, params, cancellation);

        match &result {
            Ok(_) => self.record_success(),
            Err(ExtensionCallError::Application(_)) => {}
            Err(ExtensionCallError::Cancelled) => {
                // Cancellation reaps the in-flight child, so discard that dead
                // adapter without counting a supervision fault or backoff.
                self.instance = None;
                self.respawn_state = RespawnState::Ready;
            }
            Err(ExtensionCallError::Fault(_)) => {
                self.record_fault();
                self.publish_supervised_generation();
            }
        }
        result
    }

    fn deliver_event(&mut self, event: extension_protocol::Event) -> Result<(), ExtensionFault> {
        if let Err(fault) = self.ensure_instance() {
            self.publish_supervised_generation();
            return Err(fault);
        }

        let result = self
            .instance
            .as_mut()
            .expect("ensure_instance succeeded")
            .deliver_event(event);

        match &result {
            Ok(()) => self.record_success(),
            Err(_) => {
                self.record_fault();
                self.publish_supervised_generation();
            }
        }
        result
    }

    fn shutdown(&mut self) {
        if let Some(mut inst) = self.instance.take() {
            inst.shutdown();
        }
    }

    fn shutdown_until(&mut self, deadline: Instant) -> Result<(), ExtensionFault> {
        if let Some(mut instance) = self.instance.take() {
            instance.shutdown_until(deadline)
        } else {
            Ok(())
        }
    }
}
