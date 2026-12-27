use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use extension_protocol::{
    Capability, EventKind, ExtensionManifest, InitResult, PROTOCOL_VERSION, ReloadPolicy,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::domain::extension_host::{
    CancellationSignal, ExtensionBuildId, ExtensionGeneration, ExtensionId, ExtensionInstance,
    ExtensionProcessGeneration, ExtensionSlot, ExtensionSlotError, ReloadToken,
};

#[allow(dead_code)] // Consumed by the T014 delivery adapter; unit fakes exercise it here.
pub struct ReloadActivation {
    slot: Arc<ExtensionSlot>,
    deadline: Instant,
    decision: Mutex<ActivationDecision>,
}

#[allow(dead_code)] // Committed/failed are produced through the T014-facing commit method.
enum ActivationDecision {
    Pending {
        token: ReloadToken,
        candidate: Box<dyn PreparedReloadCandidate>,
    },
    Committed(Option<ExtensionGeneration>),
    Failed(Option<ExtensionGeneration>),
    Cancelled,
}

enum ActivationOutcome {
    Pending {
        token: ReloadToken,
        candidate: Box<dyn PreparedReloadCandidate>,
    },
    Committed(ExtensionGeneration),
    Failed(ExtensionGeneration),
    Cancelled,
}

impl ReloadActivation {
    fn new(
        slot: Arc<ExtensionSlot>,
        token: ReloadToken,
        candidate: Box<dyn PreparedReloadCandidate>,
        deadline: Instant,
    ) -> Self {
        Self {
            slot,
            deadline,
            decision: Mutex::new(ActivationDecision::Pending { token, candidate }),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(
        slot: Arc<ExtensionSlot>,
        token: ReloadToken,
        candidate: Box<dyn PreparedReloadCandidate>,
        deadline: Instant,
    ) -> Self {
        Self::new(slot, token, candidate, deadline)
    }

    #[allow(dead_code)]
    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }

    #[allow(dead_code)]
    pub(crate) fn commit(&self) -> Result<(), ()> {
        self.commit_with(std::convert::identity)
    }

    pub(crate) fn commit_with(
        &self,
        prepare: impl FnOnce(ExtensionGeneration) -> ExtensionGeneration,
    ) -> Result<(), ()> {
        let mut decision = self
            .decision
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let pending = std::mem::replace(&mut *decision, ActivationDecision::Cancelled);
        let ActivationDecision::Pending { token, candidate } = pending else {
            *decision = pending;
            return Err(());
        };
        match self
            .slot
            .commit_generation(token, prepare(candidate.into_generation()))
        {
            Ok(previous) => {
                *decision = ActivationDecision::Committed(Some(previous));
                Ok(())
            }
            Err(error) => {
                let (_, candidate) = error.into_parts();
                *decision = ActivationDecision::Failed(Some(candidate));
                Err(())
            }
        }
    }

    pub(crate) fn slot(&self) -> crate::domain::extension_host::WeakExtensionSlot {
        self.slot.downgrade()
    }

    pub(crate) fn is_committed(&self) -> bool {
        matches!(
            &*self
                .decision
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
            ActivationDecision::Committed(_)
        )
    }

    fn finish(&self) -> ActivationOutcome {
        let mut decision = self
            .decision
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        match &mut *decision {
            ActivationDecision::Pending { .. } => {
                match std::mem::replace(&mut *decision, ActivationDecision::Cancelled) {
                    ActivationDecision::Pending { token, candidate } => {
                        ActivationOutcome::Pending { token, candidate }
                    }
                    ActivationDecision::Committed(previous) => previous
                        .map(ActivationOutcome::Committed)
                        .unwrap_or(ActivationOutcome::Cancelled),
                    ActivationDecision::Failed(candidate) => candidate
                        .map(ActivationOutcome::Failed)
                        .unwrap_or(ActivationOutcome::Cancelled),
                    ActivationDecision::Cancelled => ActivationOutcome::Cancelled,
                }
            }
            ActivationDecision::Committed(previous) => previous
                .take()
                .map(ActivationOutcome::Committed)
                .unwrap_or(ActivationOutcome::Cancelled),
            ActivationDecision::Failed(candidate) => candidate
                .take()
                .map(ActivationOutcome::Failed)
                .unwrap_or(ActivationOutcome::Cancelled),
            ActivationDecision::Cancelled => ActivationOutcome::Cancelled,
        }
    }
}

pub struct ReloadRequest {
    pub extension_id: ExtensionId,
}

pub struct ReloadBounds {
    pub operation: Duration,
    pub initialize: Duration,
    pub drain: Duration,
    pub event_buffer_capacity: NonZeroUsize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReloadStatus {
    Activated,
    Rejected,
    Aborted,
    ReloadNotConfigured,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReloadPhase {
    Inspect,
    Fence,
    Prepare,
    Validate,
    Drain,
    Commit,
    Cleanup,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReloadReason {
    UnknownExtension,
    Disabled,
    Quarantined,
    Unsupported,
    NotRunning,
    StateOwned,
    ConcurrentReload,
    CandidateCrashed,
    CandidateInitializeFailed,
    CandidateInitializeTimedOut,
    CandidateExited,
    ContractMismatch(ContractField),
    MutationDenied,
    EventBufferOverflow,
    DrainDeadlineExceeded,
    ActiveGenerationChanged,
    DaemonStopping,
    CleanupFailed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReloadResult {
    pub status: ReloadStatus,
    pub extension_id: ExtensionId,
    pub active_build: Option<ExtensionBuildId>,
    pub previous_build: Option<ExtensionBuildId>,
    pub active_generation: Option<ExtensionProcessGeneration>,
    pub previous_generation: Option<ExtensionProcessGeneration>,
    pub reason: Option<ReloadReason>,
    pub restart_required: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReloadFenceToken(u64);

impl ReloadFenceToken {
    pub fn new(value: u64) -> Self {
        Self(value)
    }

    pub fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReloadError {
    #[error("reload cancelled")]
    Cancelled,
    #[error("reload failed during {phase:?}")]
    Internal { phase: ReloadPhase },
}

pub struct ReloadTarget {
    pub slot: Arc<ExtensionSlot>,
    pub contract: ExtensionContract,
    pub build_id: ExtensionBuildId,
    pub generation: ExtensionProcessGeneration,
    pub state_owned: bool,
}

pub enum ReloadTargetState {
    Unknown,
    Disabled,
    NotRunning,
    Running(ReloadTarget),
}

pub trait ReloadTargetPort: Send + Sync {
    fn inspect(&self, extension_id: &ExtensionId) -> ReloadTargetState;
}

pub trait PreparedReloadCandidate: Send {
    fn contract_source(&self) -> (&ExtensionManifest, &InitResult);
    fn build_id(&self) -> &ExtensionBuildId;
    fn generation(&self) -> ExtensionProcessGeneration;
    fn routing_instance(&self) -> Arc<Mutex<Box<dyn ExtensionInstance>>>;
    fn is_alive(&mut self) -> bool;
    fn into_generation(self: Box<Self>) -> ExtensionGeneration;
    fn cleanup(self: Box<Self>, cleanup_deadline: Instant) -> Result<(), ReloadReason>;
}

pub trait ReloadCandidatePort: Send + Sync {
    fn prepare(
        &self,
        extension_id: &ExtensionId,
        generation: ExtensionProcessGeneration,
        initialize_deadline: Instant,
        cancellation: &dyn CancellationSignal,
    ) -> Result<Box<dyn PreparedReloadCandidate>, ReloadReason>;

    fn retire(
        &self,
        generation: ExtensionGeneration,
        cleanup_deadline: Instant,
    ) -> Result<(), ReloadReason>;
}

pub trait ReloadEventPort: Send + Sync {
    fn begin(
        &self,
        extension_id: &ExtensionId,
        generation: ExtensionProcessGeneration,
        capacity: NonZeroUsize,
    ) -> Result<ReloadFenceToken, ReloadReason>;

    fn catch_up(
        &self,
        fence: ReloadFenceToken,
        candidate: &dyn PreparedReloadCandidate,
        deadline: Instant,
        cancellation: &dyn CancellationSignal,
    ) -> Result<(), ReloadReason>;

    fn activate(
        &self,
        fence: ReloadFenceToken,
        activation: Arc<ReloadActivation>,
        cancellation: &dyn CancellationSignal,
    ) -> Result<(), ReloadReason>;

    fn abort(&self, fence: ReloadFenceToken);
}

pub trait ReloadClock: Send + Sync {
    fn now(&self) -> Instant;
    fn remaining(&self, deadline: Instant) -> Duration;
}

pub(crate) trait ReloadRegistration: Send + Sync {
    fn register(&self) -> Option<Box<dyn CancellationSignal>>;
}

pub(crate) trait ReloadTransitionObserver: Send + Sync {
    fn admission_paused(&self, extension_id: &ExtensionId);
    fn admission_restored(&self, extension_id: &ExtensionId);
}

struct NoopReloadTransitionObserver;

impl ReloadTransitionObserver for NoopReloadTransitionObserver {
    fn admission_paused(&self, _extension_id: &ExtensionId) {}
    fn admission_restored(&self, _extension_id: &ExtensionId) {}
}

struct CombinedCancellation<'a> {
    caller: &'a dyn CancellationSignal,
    registration: Option<&'a dyn CancellationSignal>,
}

impl CancellationSignal for CombinedCancellation<'_> {
    fn is_cancelled(&self) -> bool {
        self.caller.is_cancelled()
            || self
                .registration
                .is_some_and(CancellationSignal::is_cancelled)
    }
}

pub struct ReloadCoordinator {
    targets: Option<Arc<dyn ReloadTargetPort>>,
    candidates: Option<Arc<dyn ReloadCandidatePort>>,
    events: Option<Arc<dyn ReloadEventPort>>,
    clock: Option<Arc<dyn ReloadClock>>,
    bounds: Option<ReloadBounds>,
    registration: Option<Arc<dyn ReloadRegistration>>,
    observer: Arc<dyn ReloadTransitionObserver>,
}

impl ReloadCoordinator {
    pub fn new(
        targets: Arc<dyn ReloadTargetPort>,
        candidates: Arc<dyn ReloadCandidatePort>,
        events: Arc<dyn ReloadEventPort>,
        clock: Arc<dyn ReloadClock>,
        bounds: Option<ReloadBounds>,
    ) -> Self {
        Self {
            targets: Some(targets),
            candidates: Some(candidates),
            events: Some(events),
            clock: Some(clock),
            bounds,
            registration: None,
            observer: Arc::new(NoopReloadTransitionObserver),
        }
    }

    pub fn unavailable() -> Self {
        Self {
            targets: None,
            candidates: None,
            events: None,
            clock: None,
            bounds: None,
            registration: None,
            observer: Arc::new(NoopReloadTransitionObserver),
        }
    }

    pub(crate) fn with_registration(mut self, registration: Arc<dyn ReloadRegistration>) -> Self {
        self.registration = Some(registration);
        self
    }

    #[allow(dead_code)]
    pub(crate) fn with_transition_observer(
        mut self,
        observer: Arc<dyn ReloadTransitionObserver>,
    ) -> Self {
        self.observer = observer;
        self
    }

    pub fn reload(
        &self,
        request: &ReloadRequest,
        cancellation: &dyn CancellationSignal,
    ) -> Result<ReloadResult, ReloadError> {
        let Some(targets) = &self.targets else {
            return Ok(result_without_active(
                request,
                ReloadStatus::Rejected,
                Some(ReloadReason::UnknownExtension),
            ));
        };

        let registration_guard = match &self.registration {
            Some(registration) => registration.register(),
            None => None,
        };
        let registration_closed = self.registration.is_some() && registration_guard.is_none();
        let combined = CombinedCancellation {
            caller: cancellation,
            registration: registration_guard.as_deref(),
        };

        if combined.is_cancelled() {
            return Err(ReloadError::Cancelled);
        }

        let target = match targets.inspect(&request.extension_id) {
            ReloadTargetState::Unknown => {
                return Ok(result_without_active(
                    request,
                    ReloadStatus::Rejected,
                    Some(ReloadReason::UnknownExtension),
                ));
            }
            ReloadTargetState::Disabled => {
                return Ok(result_without_active(
                    request,
                    ReloadStatus::Rejected,
                    Some(ReloadReason::Disabled),
                ));
            }
            ReloadTargetState::NotRunning => {
                return Ok(result_without_active(
                    request,
                    ReloadStatus::Rejected,
                    Some(ReloadReason::NotRunning),
                ));
            }
            ReloadTargetState::Running(target) => target,
        };

        if registration_closed {
            return Ok(result_with_active(
                request,
                &target,
                ReloadStatus::Aborted,
                Some(ReloadReason::DaemonStopping),
            ));
        }
        if target.contract.reload_policy != ReloadPolicy::Stateless {
            return Ok(result_with_active(
                request,
                &target,
                ReloadStatus::Rejected,
                Some(ReloadReason::Unsupported),
            ));
        }
        if target.state_owned {
            return Ok(result_with_active(
                request,
                &target,
                ReloadStatus::Rejected,
                Some(ReloadReason::StateOwned),
            ));
        }

        let Some(bounds) = self.bounds.as_ref().filter(|bounds| {
            !bounds.operation.is_zero() && !bounds.initialize.is_zero() && !bounds.drain.is_zero()
        }) else {
            return Ok(result_with_active(
                request,
                &target,
                ReloadStatus::ReloadNotConfigured,
                None,
            ));
        };
        let candidates = self.candidates.as_ref().ok_or(ReloadError::Internal {
            phase: ReloadPhase::Prepare,
        })?;
        let events = self.events.as_ref().ok_or(ReloadError::Internal {
            phase: ReloadPhase::Fence,
        })?;
        let clock = self.clock.as_ref().ok_or(ReloadError::Internal {
            phase: ReloadPhase::Inspect,
        })?;
        let started_at = clock.now();
        let operation_deadline =
            started_at
                .checked_add(bounds.operation)
                .ok_or(ReloadError::Internal {
                    phase: ReloadPhase::Inspect,
                })?;

        let next_generation = target
            .generation
            .get()
            .checked_add(1)
            .map(ExtensionProcessGeneration::new)
            .ok_or(ReloadError::Internal {
                phase: ReloadPhase::Prepare,
            })?;

        let token = match target.slot.try_begin_reload(target.generation) {
            Ok(token) => token,
            Err(error) => {
                return Ok(result_with_active(
                    request,
                    &target,
                    ReloadStatus::Rejected,
                    Some(reason_from_slot_error(error)),
                ));
            }
        };

        let fence = match events.begin(
            &request.extension_id,
            target.generation,
            bounds.event_buffer_capacity,
        ) {
            Ok(fence) => fence,
            Err(reason) => {
                target.slot.abort_reload(token);
                return Ok(result_with_active(
                    request,
                    &target,
                    ReloadStatus::Aborted,
                    Some(reason),
                ));
            }
        };

        let initialize_deadline = started_at
            .checked_add(bounds.initialize)
            .unwrap_or(operation_deadline)
            .min(operation_deadline);
        if clock.remaining(operation_deadline).is_zero() {
            events.abort(fence);
            target.slot.abort_reload(token);
            return Ok(result_with_active(
                request,
                &target,
                ReloadStatus::Rejected,
                Some(ReloadReason::CandidateInitializeTimedOut),
            ));
        }
        let mut candidate = match candidates.prepare(
            &request.extension_id,
            next_generation,
            initialize_deadline,
            &combined,
        ) {
            Ok(candidate) => candidate,
            Err(reason) => {
                events.abort(fence);
                target.slot.abort_reload(token);
                if combined.is_cancelled() {
                    return Err(ReloadError::Cancelled);
                }
                return Ok(result_with_active(
                    request,
                    &target,
                    ReloadStatus::Rejected,
                    Some(reason),
                ));
            }
        };
        let rollback = |token, candidate: Box<dyn PreparedReloadCandidate>, paused: bool| {
            events.abort(fence);
            target.slot.abort_reload(token);
            if paused {
                self.observer.admission_restored(&request.extension_id);
            }
            candidate.cleanup(operation_deadline)
        };
        let reject = |token, candidate, status, reason, paused| {
            let cleanup = rollback(token, candidate, paused);
            result_with_active(
                request,
                &target,
                status,
                Some(if cleanup.is_err() {
                    ReloadReason::CleanupFailed
                } else {
                    reason
                }),
            )
        };

        if combined.is_cancelled() {
            let _ = rollback(token, candidate, false);
            return Err(ReloadError::Cancelled);
        }
        if let Err(reason) = validate_candidate(&target.contract, candidate.as_mut()) {
            return Ok(reject(
                token,
                candidate,
                ReloadStatus::Rejected,
                reason,
                false,
            ));
        }
        if let Err(reason) =
            events.catch_up(fence, candidate.as_ref(), operation_deadline, &combined)
        {
            return Ok(reject(
                token,
                candidate,
                ReloadStatus::Aborted,
                reason,
                false,
            ));
        }
        if combined.is_cancelled() {
            let _ = rollback(token, candidate, false);
            return Err(ReloadError::Cancelled);
        }
        if let Err(error) = target.slot.pause_admission(&token) {
            return Ok(reject(
                token,
                candidate,
                ReloadStatus::Aborted,
                reason_from_slot_error(error),
                false,
            ));
        }
        self.observer.admission_paused(&request.extension_id);
        let drain_deadline = clock
            .now()
            .checked_add(bounds.drain)
            .unwrap_or(operation_deadline)
            .min(operation_deadline);
        if let Err(error) = target
            .slot
            .wait_for_drain(&token, drain_deadline, &combined)
        {
            let _ = rollback(token, candidate, true);
            if error == ExtensionSlotError::Cancelled || combined.is_cancelled() {
                return Err(ReloadError::Cancelled);
            }
            return Ok(result_with_active(
                request,
                &target,
                ReloadStatus::Aborted,
                Some(reason_from_slot_error(error)),
            ));
        }
        if !candidate.is_alive() {
            return Ok(reject(
                token,
                candidate,
                ReloadStatus::Rejected,
                ReloadReason::CandidateExited,
                true,
            ));
        }
        let candidate_build = candidate.build_id().clone();
        let candidate_generation = candidate.generation();
        let activation_deadline = drain_deadline
            .checked_add(Duration::from_millis(100))
            .unwrap_or(operation_deadline)
            .min(operation_deadline);
        let activation = Arc::new(ReloadActivation::new(
            Arc::clone(&target.slot),
            token,
            candidate,
            activation_deadline,
        ));
        let activation_result = events.activate(fence, Arc::clone(&activation), &combined);
        let outcome = activation.finish();

        match outcome {
            ActivationOutcome::Pending { token, candidate } => {
                let cleanup = rollback(token, candidate, true);
                if combined.is_cancelled() {
                    return Err(ReloadError::Cancelled);
                }
                if cleanup.is_err() {
                    return Ok(result_with_active(
                        request,
                        &target,
                        ReloadStatus::Aborted,
                        Some(ReloadReason::CleanupFailed),
                    ));
                }
                match activation_result {
                    Err(reason) => Ok(result_with_active(
                        request,
                        &target,
                        ReloadStatus::Aborted,
                        Some(reason),
                    )),
                    Ok(()) => Err(ReloadError::Internal {
                        phase: ReloadPhase::Commit,
                    }),
                }
            }
            ActivationOutcome::Failed(candidate) => {
                events.abort(fence);
                self.observer.admission_restored(&request.extension_id);
                let cleanup = candidates.retire(candidate, operation_deadline);
                Ok(result_with_active(
                    request,
                    &target,
                    ReloadStatus::Aborted,
                    Some(if cleanup.is_err() {
                        ReloadReason::CleanupFailed
                    } else {
                        ReloadReason::ActiveGenerationChanged
                    }),
                ))
            }
            ActivationOutcome::Cancelled => {
                self.observer.admission_restored(&request.extension_id);
                Err(ReloadError::Internal {
                    phase: ReloadPhase::Commit,
                })
            }
            ActivationOutcome::Committed(previous) => {
                self.observer.admission_restored(&request.extension_id);
                let previous_build = previous.build_id().clone();
                let previous_generation = previous.generation();
                let cleanup = candidates.retire(previous, operation_deadline);
                Ok(ReloadResult {
                    status: ReloadStatus::Activated,
                    extension_id: request.extension_id.clone(),
                    active_build: Some(candidate_build),
                    previous_build: Some(previous_build),
                    active_generation: Some(candidate_generation),
                    previous_generation: Some(previous_generation),
                    reason: cleanup.err().map(|_| ReloadReason::CleanupFailed),
                    restart_required: false,
                })
            }
        }
    }
}

fn validate_candidate(
    active: &ExtensionContract,
    candidate: &mut dyn PreparedReloadCandidate,
) -> Result<(), ReloadReason> {
    let (manifest, initialized) = candidate.contract_source();
    let contract = ExtensionContract::from_initialized(manifest, initialized)
        .map_err(contract_error_reason)?;
    active.compare(&contract).map_err(contract_error_reason)?;
    if !candidate.is_alive() {
        return Err(ReloadReason::CandidateExited);
    }
    Ok(())
}

fn reason_from_slot_error(error: ExtensionSlotError) -> ReloadReason {
    match error {
        ExtensionSlotError::ReloadInProgress => ReloadReason::ConcurrentReload,
        ExtensionSlotError::Quarantined => ReloadReason::Quarantined,
        ExtensionSlotError::Stopping | ExtensionSlotError::Cancelled => {
            ReloadReason::DaemonStopping
        }
        ExtensionSlotError::DrainDeadlineExceeded => ReloadReason::DrainDeadlineExceeded,
        ExtensionSlotError::GenerationChanged => ReloadReason::ActiveGenerationChanged,
    }
}

fn contract_error_reason(error: ContractError) -> ReloadReason {
    let field = match error {
        ContractError::MalformedSchema { .. } | ContractError::DuplicateSchemaValue { .. } => {
            ContractField::ToolSchema
        }
        ContractError::DuplicateTool { .. } => ContractField::ToolSet,
        ContractError::UnknownCapability { .. } => ContractField::Permissions,
        ContractError::UnknownEvent { .. } => ContractField::Events,
        ContractError::Mismatch(mismatch) => mismatch.field,
    };
    ReloadReason::ContractMismatch(field)
}

fn result_without_active(
    request: &ReloadRequest,
    status: ReloadStatus,
    reason: Option<ReloadReason>,
) -> ReloadResult {
    ReloadResult {
        status,
        extension_id: request.extension_id.clone(),
        active_build: None,
        previous_build: None,
        active_generation: None,
        previous_generation: None,
        restart_required: matches!(reason, Some(ReloadReason::ContractMismatch(_))),
        reason,
    }
}

fn result_with_active(
    request: &ReloadRequest,
    target: &ReloadTarget,
    status: ReloadStatus,
    reason: Option<ReloadReason>,
) -> ReloadResult {
    ReloadResult {
        status,
        extension_id: request.extension_id.clone(),
        active_build: Some(target.build_id.clone()),
        previous_build: None,
        active_generation: Some(target.generation),
        previous_generation: None,
        restart_required: matches!(reason, Some(ReloadReason::ContractMismatch(_))),
        reason,
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct CanonicalJson(Vec<u8>);

impl fmt::Debug for CanonicalJson {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("CanonicalJson")
            .field(&fingerprint(&self.0))
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanonicalToolContract {
    pub description: String,
    pub schema: CanonicalJson,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ExtensionContract {
    pub extension_id: ExtensionId,
    pub protocol_version: u32,
    pub reload_policy: ReloadPolicy,
    pub permissions: Vec<Capability>,
    pub capabilities: Vec<Capability>,
    pub events: Vec<EventKind>,
    pub tools: BTreeMap<String, CanonicalToolContract>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContractField {
    Identity,
    ProtocolVersion,
    ReloadPolicy,
    Permissions,
    Capabilities,
    Events,
    ToolSet,
    ToolDescription,
    ToolSchema,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContractMismatch {
    pub field: ContractField,
    pub active: String,
    pub candidate: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContractError {
    MalformedSchema { tool: String },
    DuplicateSchemaValue { tool: String, keyword: String },
    DuplicateTool { tool: String },
    UnknownCapability { capability_fingerprint: String },
    UnknownEvent { event_fingerprint: String },
    Mismatch(ContractMismatch),
}

impl ExtensionContract {
    pub fn from_initialized(
        manifest: &ExtensionManifest,
        initialized: &InitResult,
    ) -> Result<Self, ContractError> {
        let permissions = parse_capabilities(&manifest.capabilities.required)?;

        let mut capabilities = initialized.capabilities.clone();
        capabilities.sort_by(|left, right| left.as_wire_name().cmp(right.as_wire_name()));
        capabilities.dedup_by(|left, right| left.as_wire_name() == right.as_wire_name());

        let mut events = manifest.events.subscribe.clone();
        events.extend(initialized.events.iter().cloned());
        let events = parse_events(&events)?;

        let mut tools = BTreeMap::new();
        for declaration in &initialized.tools {
            let tool = bounded_tool_name(&declaration.name);
            let contract = CanonicalToolContract {
                description: declaration.description.clone(),
                schema: canonicalize_schema(&tool, &declaration.schema_json)?,
            };
            if tools.insert(declaration.name.clone(), contract).is_some() {
                return Err(ContractError::DuplicateTool { tool });
            }
        }

        Ok(Self {
            extension_id: ExtensionId::new(&manifest.name),
            protocol_version: PROTOCOL_VERSION,
            reload_policy: manifest.reload.clone(),
            permissions,
            capabilities,
            events,
            tools,
        })
    }

    pub fn compare(&self, candidate: &Self) -> Result<(), ContractError> {
        if self.extension_id != candidate.extension_id {
            return mismatch(
                ContractField::Identity,
                fingerprint(self.extension_id.as_str().as_bytes()),
                fingerprint(candidate.extension_id.as_str().as_bytes()),
            );
        }
        if self.protocol_version != candidate.protocol_version {
            return mismatch(
                ContractField::ProtocolVersion,
                self.protocol_version.to_string(),
                candidate.protocol_version.to_string(),
            );
        }
        if self.reload_policy != candidate.reload_policy {
            return mismatch(
                ContractField::ReloadPolicy,
                reload_policy_label(&self.reload_policy).to_owned(),
                reload_policy_label(&candidate.reload_policy).to_owned(),
            );
        }
        if self.permissions != candidate.permissions {
            return mismatch(
                ContractField::Permissions,
                capability_fingerprint(&self.permissions),
                capability_fingerprint(&candidate.permissions),
            );
        }
        if self.capabilities != candidate.capabilities {
            return mismatch(
                ContractField::Capabilities,
                capability_fingerprint(&self.capabilities),
                capability_fingerprint(&candidate.capabilities),
            );
        }
        if self.events != candidate.events {
            return mismatch(
                ContractField::Events,
                event_fingerprint(&self.events),
                event_fingerprint(&candidate.events),
            );
        }
        if self.tools.keys().ne(candidate.tools.keys()) {
            return mismatch(
                ContractField::ToolSet,
                tool_set_fingerprint(&self.tools),
                tool_set_fingerprint(&candidate.tools),
            );
        }

        for (name, active) in &self.tools {
            let candidate = &candidate.tools[name];
            if active.description != candidate.description {
                return mismatch(
                    ContractField::ToolDescription,
                    named_value_fingerprint(name, active.description.as_bytes()),
                    named_value_fingerprint(name, candidate.description.as_bytes()),
                );
            }
            if active.schema != candidate.schema {
                return mismatch(
                    ContractField::ToolSchema,
                    named_value_fingerprint(name, &active.schema.0),
                    named_value_fingerprint(name, &candidate.schema.0),
                );
            }
        }

        Ok(())
    }
}

impl fmt::Display for ContractError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedSchema { tool } => {
                write!(formatter, "malformed schema for tool {tool}")
            }
            Self::DuplicateSchemaValue { tool, keyword } => {
                write!(
                    formatter,
                    "duplicate {keyword} schema value for tool {tool}"
                )
            }
            Self::DuplicateTool { tool } => write!(formatter, "duplicate tool {tool}"),
            Self::UnknownCapability {
                capability_fingerprint,
            } => write!(formatter, "unknown capability {capability_fingerprint}"),
            Self::UnknownEvent { event_fingerprint } => {
                write!(formatter, "unknown event {event_fingerprint}")
            }
            Self::Mismatch(mismatch) => write!(
                formatter,
                "contract mismatch in {:?}: active={}, candidate={}",
                mismatch.field, mismatch.active, mismatch.candidate
            ),
        }
    }
}

impl std::error::Error for ContractError {}

fn parse_capabilities(values: &[String]) -> Result<Vec<Capability>, ContractError> {
    let mut capabilities = values
        .iter()
        .map(|value| {
            Capability::from_wire_name(value).ok_or_else(|| ContractError::UnknownCapability {
                capability_fingerprint: fingerprint(value.as_bytes()),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    capabilities.sort_by(|left, right| left.as_wire_name().cmp(right.as_wire_name()));
    capabilities.dedup_by(|left, right| left.as_wire_name() == right.as_wire_name());
    Ok(capabilities)
}

fn parse_events(values: &[String]) -> Result<Vec<EventKind>, ContractError> {
    let mut events = values
        .iter()
        .map(|value| {
            EventKind::from_wire_name(value).ok_or_else(|| ContractError::UnknownEvent {
                event_fingerprint: fingerprint(value.as_bytes()),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    events.sort_by(|left, right| left.as_wire_name().cmp(right.as_wire_name()));
    events.dedup_by(|left, right| left.as_wire_name() == right.as_wire_name());
    Ok(events)
}

fn canonicalize_schema(tool: &str, schema: &str) -> Result<CanonicalJson, ContractError> {
    let value: Value =
        serde_json::from_str(schema).map_err(|_| ContractError::MalformedSchema {
            tool: tool.to_owned(),
        })?;
    canonicalize_value(
        &value,
        tool,
        ArraySemantics::Ordered,
        CanonicalizationContext::Schema,
    )
    .map(CanonicalJson)
}

#[derive(Clone, Copy)]
enum ArraySemantics {
    Ordered,
    Set {
        keyword: &'static str,
        reject_duplicates: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CanonicalizationContext {
    Schema,
    Instance,
}

fn canonicalize_value(
    value: &Value,
    tool: &str,
    array_semantics: ArraySemantics,
    context: CanonicalizationContext,
) -> Result<Vec<u8>, ContractError> {
    match value {
        Value::Object(members) => canonicalize_object(members, tool, context),
        Value::Array(values) => canonicalize_array(values, tool, array_semantics, context),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            serde_json::to_vec(value).map_err(|_| ContractError::MalformedSchema {
                tool: tool.to_owned(),
            })
        }
    }
}

fn canonicalize_object(
    members: &serde_json::Map<String, Value>,
    tool: &str,
    context: CanonicalizationContext,
) -> Result<Vec<u8>, ContractError> {
    let mut names: Vec<_> = members.keys().collect();
    names.sort_unstable();
    let mut encoded = vec![b'{'];
    for (index, name) in names.into_iter().enumerate() {
        if index != 0 {
            encoded.push(b',');
        }
        encoded.extend(
            serde_json::to_vec(name).map_err(|_| ContractError::MalformedSchema {
                tool: tool.to_owned(),
            })?,
        );
        encoded.push(b':');
        let value = &members[name];
        let child = if context == CanonicalizationContext::Schema && name == "dependentRequired" {
            canonicalize_dependent_required(value, tool)?
        } else {
            let child_context = if context == CanonicalizationContext::Schema
                && matches!(name.as_str(), "const" | "enum")
            {
                CanonicalizationContext::Instance
            } else {
                context
            };
            let array_semantics = if context == CanonicalizationContext::Schema {
                keyword_array_semantics(name)
            } else {
                ArraySemantics::Ordered
            };
            canonicalize_value(value, tool, array_semantics, child_context)?
        };
        encoded.extend(child);
    }
    encoded.push(b'}');
    Ok(encoded)
}

fn canonicalize_dependent_required(value: &Value, tool: &str) -> Result<Vec<u8>, ContractError> {
    let Value::Object(members) = value else {
        return canonicalize_value(
            value,
            tool,
            ArraySemantics::Ordered,
            CanonicalizationContext::Schema,
        );
    };

    let mut names: Vec<_> = members.keys().collect();
    names.sort_unstable();
    let mut encoded = vec![b'{'];
    for (index, name) in names.into_iter().enumerate() {
        if index != 0 {
            encoded.push(b',');
        }
        encoded.extend(
            serde_json::to_vec(name).map_err(|_| ContractError::MalformedSchema {
                tool: tool.to_owned(),
            })?,
        );
        encoded.push(b':');
        encoded.extend(canonicalize_value(
            &members[name],
            tool,
            ArraySemantics::Set {
                keyword: "dependentRequired",
                reject_duplicates: true,
            },
            CanonicalizationContext::Instance,
        )?);
    }
    encoded.push(b'}');
    Ok(encoded)
}

fn canonicalize_array(
    values: &[Value],
    tool: &str,
    semantics: ArraySemantics,
    element_context: CanonicalizationContext,
) -> Result<Vec<u8>, ContractError> {
    let mut elements = values
        .iter()
        .map(|value| canonicalize_value(value, tool, ArraySemantics::Ordered, element_context))
        .collect::<Result<Vec<_>, _>>()?;

    if let ArraySemantics::Set {
        keyword,
        reject_duplicates,
    } = semantics
    {
        elements.sort_unstable();
        if reject_duplicates && elements.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(ContractError::DuplicateSchemaValue {
                tool: tool.to_owned(),
                keyword: keyword.to_owned(),
            });
        }
    }

    let mut encoded = vec![b'['];
    for (index, element) in elements.into_iter().enumerate() {
        if index != 0 {
            encoded.push(b',');
        }
        encoded.extend(element);
    }
    encoded.push(b']');
    Ok(encoded)
}

fn keyword_array_semantics(keyword: &str) -> ArraySemantics {
    match keyword {
        "required" => ArraySemantics::Set {
            keyword: "required",
            reject_duplicates: true,
        },
        "enum" => ArraySemantics::Set {
            keyword: "enum",
            reject_duplicates: true,
        },
        "type" => ArraySemantics::Set {
            keyword: "type",
            reject_duplicates: true,
        },
        "allOf" => ArraySemantics::Set {
            keyword: "allOf",
            reject_duplicates: false,
        },
        "anyOf" => ArraySemantics::Set {
            keyword: "anyOf",
            reject_duplicates: false,
        },
        "oneOf" => ArraySemantics::Set {
            keyword: "oneOf",
            reject_duplicates: false,
        },
        _ => ArraySemantics::Ordered,
    }
}

fn bounded_tool_name(name: &str) -> String {
    if name.len() <= 128 {
        name.to_owned()
    } else {
        fingerprint(name.as_bytes())
    }
}

fn mismatch<T>(
    field: ContractField,
    active: String,
    candidate: String,
) -> Result<T, ContractError> {
    Err(ContractError::Mismatch(ContractMismatch {
        field,
        active,
        candidate,
    }))
}

fn fingerprint(value: &[u8]) -> String {
    Sha256::digest(value)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn framed_fingerprint<'a>(values: impl IntoIterator<Item = &'a [u8]>) -> String {
    let mut digest = Sha256::new();
    for value in values {
        digest.update(value.len().to_be_bytes());
        digest.update(value);
    }
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn capability_fingerprint(values: &[Capability]) -> String {
    framed_fingerprint(values.iter().map(|value| value.as_wire_name().as_bytes()))
}

fn event_fingerprint(values: &[EventKind]) -> String {
    framed_fingerprint(values.iter().map(|value| value.as_wire_name().as_bytes()))
}

fn tool_set_fingerprint(tools: &BTreeMap<String, CanonicalToolContract>) -> String {
    framed_fingerprint(tools.keys().map(String::as_bytes))
}

fn named_value_fingerprint(name: &str, value: &[u8]) -> String {
    framed_fingerprint([name.as_bytes(), value])
}

fn reload_policy_label(policy: &ReloadPolicy) -> &'static str {
    match policy {
        ReloadPolicy::Unsupported => "unsupported",
        ReloadPolicy::Stateless => "stateless",
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::Read;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;

    use extension_protocol::manifest::{CapabilitiesSection, EventsSection};
    use extension_protocol::{Activation, Event, ExtensionFault, PROTOCOL_VERSION, ToolDecl};
    use serde_json::json;
    use sha2::{Digest, Sha256};

    use crate::adapters::extension::ExtensionSupervisor;
    use crate::adapters::extension::host_deps::{HostDeps, UnsupportedApplyEditsHost};
    use crate::adapters::formatter::NoOpFormatQueue;
    use crate::adapters::{InMemoryAstIndex, InMemoryFs};
    use crate::domain::extension_host::{
        EventFence, ExtensionCallError, ExtensionRegistry, InvokeError, MAX_CONSECUTIVE_FAILURES,
        NeverCancelled,
    };
    use crate::ports::ExtensionHostPort;

    use super::*;

    const SECRET_SCHEMA: &str = "PRIVATE_SCHEMA_SENTINEL";
    const SECRET_CONTENT: &str = "PRIVATE_CONTENT_SENTINEL";
    const SECRET_PATH: &str = "/private/workspace/sentinel";
    const SECRET_ARGV: &str = "--secret=ARGV_SENTINEL";
    const SECRET_CAPABILITY: &str = "PRIVATE_CAPABILITY_SENTINEL";
    const SECRET_EVENT: &str = "event/PRIVATE_EVENT_SENTINEL";

    #[derive(Default)]
    struct TestCancellation(AtomicBool);

    impl TestCancellation {
        fn cancel(&self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    impl CancellationSignal for TestCancellation {
        fn is_cancelled(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }

    struct RecordingExtension {
        manifest: ExtensionManifest,
        label: &'static str,
        calls: Arc<Mutex<Vec<&'static str>>>,
        failures_remaining: AtomicUsize,
    }

    impl RecordingExtension {
        fn new(
            manifest: ExtensionManifest,
            label: &'static str,
            calls: Arc<Mutex<Vec<&'static str>>>,
            failures: usize,
        ) -> Self {
            Self {
                manifest,
                label,
                calls,
                failures_remaining: AtomicUsize::new(failures),
            }
        }
    }

    impl ExtensionInstance for RecordingExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn call_tool(
            &mut self,
            _name: &str,
            _params: Value,
            _cancellation: &dyn CancellationSignal,
        ) -> Result<Value, ExtensionCallError> {
            self.calls.lock().unwrap().push(self.label);
            if self
                .failures_remaining
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
            {
                return Err(ExtensionCallError::Fault(ExtensionFault::Crashed {
                    code: Some(1),
                }));
            }
            Ok(Value::String(self.label.to_owned()))
        }

        fn deliver_event(&mut self, _event: Event) -> Result<(), ExtensionFault> {
            Ok(())
        }

        fn shutdown(&mut self) {}
    }

    fn build_id(seed: u8) -> ExtensionBuildId {
        ExtensionBuildId::from_digest([seed; 32])
    }

    fn make_generation(
        manifest: ExtensionManifest,
        label: &'static str,
        build: ExtensionBuildId,
        generation: u64,
        calls: Arc<Mutex<Vec<&'static str>>>,
        failures: usize,
    ) -> ExtensionGeneration {
        ExtensionGeneration::new(
            Box::new(RecordingExtension::new(manifest, label, calls, failures)),
            build,
            ExtensionProcessGeneration::new(generation),
        )
    }

    fn registry_with_generation(
        label: &'static str,
        build: ExtensionBuildId,
        generation_number: u64,
        failures: usize,
    ) -> (
        ExtensionRegistry,
        Arc<ExtensionSlot>,
        Arc<Mutex<Vec<&'static str>>>,
    ) {
        let (manifest, _) = base_sources();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut registry = ExtensionRegistry::new();
        registry
            .register_generation(make_generation(
                manifest,
                label,
                build,
                generation_number,
                Arc::clone(&calls),
                failures,
            ))
            .unwrap();
        let slot = registry
            .extension_slot(&ExtensionId::new("reloadable"))
            .unwrap();
        (registry, slot, calls)
    }

    fn supervisor_host_deps() -> HostDeps {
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

    struct OwnedTargetAdapter(ReloadTarget);

    impl ReloadTargetPort for OwnedTargetAdapter {
        fn inspect(&self, extension_id: &ExtensionId) -> ReloadTargetState {
            if extension_id == &self.0.contract.extension_id {
                ReloadTargetState::Running(ReloadTarget {
                    slot: Arc::clone(&self.0.slot),
                    contract: self.0.contract.clone(),
                    build_id: self.0.build_id.clone(),
                    generation: self.0.generation,
                    state_owned: self.0.state_owned,
                })
            } else {
                ReloadTargetState::Unknown
            }
        }
    }

    struct OwnedPreparedCandidate {
        manifest: ExtensionManifest,
        initialized: InitResult,
        build_id: ExtensionBuildId,
        generation: ExtensionProcessGeneration,
        owned_generation: Mutex<Option<ExtensionGeneration>>,
    }

    impl PreparedReloadCandidate for OwnedPreparedCandidate {
        fn contract_source(&self) -> (&ExtensionManifest, &InitResult) {
            (&self.manifest, &self.initialized)
        }

        fn build_id(&self) -> &ExtensionBuildId {
            &self.build_id
        }

        fn generation(&self) -> ExtensionProcessGeneration {
            self.generation
        }

        fn routing_instance(&self) -> Arc<Mutex<Box<dyn ExtensionInstance>>> {
            self.owned_generation
                .lock()
                .unwrap()
                .as_ref()
                .expect("owned candidate remains available before commit")
                .routing_instance()
        }

        fn is_alive(&mut self) -> bool {
            true
        }

        fn into_generation(self: Box<Self>) -> ExtensionGeneration {
            self.owned_generation
                .lock()
                .unwrap()
                .take()
                .expect("owned candidate commits once")
        }

        fn cleanup(self: Box<Self>, deadline: Instant) -> Result<(), ReloadReason> {
            self.into_generation()
                .shutdown_until(deadline)
                .map_err(|_| ReloadReason::CleanupFailed)
        }
    }

    struct OwnedCandidateAdapter {
        candidate: Mutex<Option<Box<dyn PreparedReloadCandidate>>>,
        retired: Mutex<Vec<(ExtensionBuildId, ExtensionProcessGeneration)>>,
    }

    impl ReloadCandidatePort for OwnedCandidateAdapter {
        fn prepare(
            &self,
            _extension_id: &ExtensionId,
            _generation: ExtensionProcessGeneration,
            _initialize_deadline: Instant,
            _cancellation: &dyn CancellationSignal,
        ) -> Result<Box<dyn PreparedReloadCandidate>, ReloadReason> {
            self.candidate
                .lock()
                .unwrap()
                .take()
                .ok_or(ReloadReason::CandidateInitializeFailed)
        }

        fn retire(
            &self,
            generation: ExtensionGeneration,
            cleanup_deadline: Instant,
        ) -> Result<(), ReloadReason> {
            self.retired
                .lock()
                .unwrap()
                .push((generation.build_id().clone(), generation.generation()));
            generation
                .shutdown_until(cleanup_deadline)
                .map_err(|_| ReloadReason::CleanupFailed)
        }
    }

    struct OwnedEventAdapter {
        fence: Mutex<EventFence>,
        generation: Mutex<Option<ExtensionProcessGeneration>>,
    }

    impl OwnedEventAdapter {
        fn new() -> Self {
            Self {
                fence: Mutex::new(EventFence::new()),
                generation: Mutex::new(None),
            }
        }
    }

    impl ReloadEventPort for OwnedEventAdapter {
        fn begin(
            &self,
            _extension_id: &ExtensionId,
            generation: ExtensionProcessGeneration,
            capacity: NonZeroUsize,
        ) -> Result<ReloadFenceToken, ReloadReason> {
            self.fence
                .lock()
                .unwrap()
                .arm(generation, 0, capacity)
                .map_err(|_| ReloadReason::MutationDenied)?;
            *self.generation.lock().unwrap() = Some(generation);
            Ok(ReloadFenceToken::new(1))
        }

        fn catch_up(
            &self,
            _fence: ReloadFenceToken,
            _candidate: &dyn PreparedReloadCandidate,
            _deadline: Instant,
            _cancellation: &dyn CancellationSignal,
        ) -> Result<(), ReloadReason> {
            let generation = self
                .generation
                .lock()
                .unwrap()
                .expect("owned fence generation");
            self.fence
                .lock()
                .unwrap()
                .take_buffered(generation)
                .map(|_| ())
                .map_err(|_| ReloadReason::EventBufferOverflow)
        }

        fn activate(
            &self,
            _fence: ReloadFenceToken,
            activation: Arc<ReloadActivation>,
            _cancellation: &dyn CancellationSignal,
        ) -> Result<(), ReloadReason> {
            activation
                .commit()
                .map_err(|_| ReloadReason::ActiveGenerationChanged)
        }

        fn abort(&self, _fence: ReloadFenceToken) {
            if let Some(generation) = *self.generation.lock().unwrap() {
                let _ = self.fence.lock().unwrap().cancel(generation);
            }
        }
    }

    #[derive(Clone)]
    enum TargetSpec {
        Unknown,
        Disabled,
        NotRunning,
        Running {
            slot: Arc<ExtensionSlot>,
            contract: ExtensionContract,
            build_id: ExtensionBuildId,
            generation: ExtensionProcessGeneration,
            state_owned: bool,
        },
    }

    struct RecordingTargets {
        spec: TargetSpec,
        trace: Arc<Mutex<Vec<&'static str>>>,
    }

    impl ReloadTargetPort for RecordingTargets {
        fn inspect(&self, _extension_id: &ExtensionId) -> ReloadTargetState {
            self.trace.lock().unwrap().push("inspect");
            match &self.spec {
                TargetSpec::Unknown => ReloadTargetState::Unknown,
                TargetSpec::Disabled => ReloadTargetState::Disabled,
                TargetSpec::NotRunning => ReloadTargetState::NotRunning,
                TargetSpec::Running {
                    slot,
                    contract,
                    build_id,
                    generation,
                    state_owned,
                } => ReloadTargetState::Running(ReloadTarget {
                    slot: Arc::clone(slot),
                    contract: contract.clone(),
                    build_id: build_id.clone(),
                    generation: *generation,
                    state_owned: *state_owned,
                }),
            }
        }
    }

    #[derive(Clone)]
    struct CandidateSpec {
        manifest: ExtensionManifest,
        initialized: InitResult,
        build_id: ExtensionBuildId,
        generation: ExtensionProcessGeneration,
        alive: bool,
        cleanup_result: Result<(), ReloadReason>,
        calls: Arc<Mutex<Vec<&'static str>>>,
        failures: usize,
    }

    enum PrepareScript {
        Candidate(Box<CandidateSpec>),
        Error(ReloadReason),
    }

    struct SupervisionTrigger {
        slot: Arc<ExtensionSlot>,
        expected: ExtensionProcessGeneration,
        replacement: Mutex<Option<ExtensionGeneration>>,
        previous: Mutex<Vec<ExtensionGeneration>>,
    }

    impl SupervisionTrigger {
        fn publish(&self) {
            let replacement = self
                .replacement
                .lock()
                .unwrap()
                .take()
                .expect("supervision replacement publishes once");
            let previous = self
                .slot
                .supervise_generation(self.expected, replacement)
                .ok()
                .expect("supervisor replacement must publish");
            self.previous.lock().unwrap().push(previous);
        }
    }

    struct TestCandidate {
        manifest: ExtensionManifest,
        initialized: InitResult,
        build_id: ExtensionBuildId,
        generation: ExtensionProcessGeneration,
        alive: bool,
        owned_generation: Mutex<Option<ExtensionGeneration>>,
        cleanup_result: Result<(), ReloadReason>,
        cleanup_count: Arc<AtomicUsize>,
        cleanup_deadlines: Arc<Mutex<Vec<Instant>>>,
        phase_clock: Option<Arc<AdvancingClock>>,
        cleanup_advance: Duration,
        cleanup_remaining: Arc<Mutex<Vec<(&'static str, Duration)>>>,
        registration_dropped: Option<Arc<AtomicBool>>,
    }

    impl PreparedReloadCandidate for TestCandidate {
        fn contract_source(&self) -> (&ExtensionManifest, &InitResult) {
            (&self.manifest, &self.initialized)
        }

        fn build_id(&self) -> &ExtensionBuildId {
            &self.build_id
        }

        fn generation(&self) -> ExtensionProcessGeneration {
            self.generation
        }

        fn routing_instance(&self) -> Arc<Mutex<Box<dyn ExtensionInstance>>> {
            self.owned_generation
                .lock()
                .unwrap()
                .as_ref()
                .expect("candidate generation is available before conversion")
                .routing_instance()
        }

        fn is_alive(&mut self) -> bool {
            self.alive
        }

        fn into_generation(self: Box<Self>) -> ExtensionGeneration {
            self.owned_generation
                .lock()
                .unwrap()
                .take()
                .expect("candidate converts exactly once")
        }

        fn cleanup(self: Box<Self>, cleanup_deadline: Instant) -> Result<(), ReloadReason> {
            if let Some(dropped) = &self.registration_dropped {
                assert!(
                    !dropped.load(Ordering::SeqCst),
                    "registration guard must outlive synchronous candidate cleanup"
                );
            }
            self.cleanup_count.fetch_add(1, Ordering::SeqCst);
            self.cleanup_deadlines
                .lock()
                .unwrap()
                .push(cleanup_deadline);
            if let Some(clock) = &self.phase_clock {
                clock.advance(self.cleanup_advance);
                self.cleanup_remaining
                    .lock()
                    .unwrap()
                    .push(("cleanup", clock.remaining(cleanup_deadline)));
            }
            self.cleanup_result.clone()
        }
    }

    struct RecordingCandidates {
        scripts: Mutex<VecDeque<PrepareScript>>,
        retire_result: Mutex<Result<(), ReloadReason>>,
        trace: Arc<Mutex<Vec<&'static str>>>,
        prepare_count: AtomicUsize,
        cleanup_count: Arc<AtomicUsize>,
        prepare_deadlines: Mutex<Vec<Instant>>,
        cleanup_deadlines: Arc<Mutex<Vec<Instant>>>,
        retired: Mutex<Vec<(ExtensionBuildId, ExtensionProcessGeneration, Instant)>>,
        cancel_on_prepare: Option<Arc<TestCancellation>>,
        cancel_registration_on_prepare: Option<Arc<AtomicBool>>,
        cancellation_observations: Arc<Mutex<Vec<(&'static str, bool)>>>,
        registration_dropped: Option<Arc<AtomicBool>>,
        phase_clock: Option<Arc<AdvancingClock>>,
        prepare_advance: Duration,
        cleanup_advance: Duration,
        phase_remaining: Arc<Mutex<Vec<(&'static str, Duration)>>>,
        supervision_on_prepare: Option<Arc<SupervisionTrigger>>,
    }

    impl RecordingCandidates {
        fn new(script: PrepareScript, trace: Arc<Mutex<Vec<&'static str>>>) -> Self {
            Self {
                scripts: Mutex::new(VecDeque::from([script])),
                retire_result: Mutex::new(Ok(())),
                trace,
                prepare_count: AtomicUsize::new(0),
                cleanup_count: Arc::new(AtomicUsize::new(0)),
                prepare_deadlines: Mutex::new(Vec::new()),
                cleanup_deadlines: Arc::new(Mutex::new(Vec::new())),
                retired: Mutex::new(Vec::new()),
                cancel_on_prepare: None,
                cancel_registration_on_prepare: None,
                cancellation_observations: Arc::new(Mutex::new(Vec::new())),
                registration_dropped: None,
                phase_clock: None,
                prepare_advance: Duration::ZERO,
                cleanup_advance: Duration::ZERO,
                phase_remaining: Arc::new(Mutex::new(Vec::new())),
                supervision_on_prepare: None,
            }
        }

        fn with_cancel_on_prepare(mut self, cancellation: Arc<TestCancellation>) -> Self {
            self.cancel_on_prepare = Some(cancellation);
            self
        }

        fn with_registration_drop_probe(mut self, dropped: Arc<AtomicBool>) -> Self {
            self.registration_dropped = Some(dropped);
            self
        }

        fn with_registration_cancel_on_prepare(mut self, cancelled: Arc<AtomicBool>) -> Self {
            self.cancel_registration_on_prepare = Some(cancelled);
            self
        }

        fn with_phase_timing(
            mut self,
            clock: Arc<AdvancingClock>,
            prepare_advance: Duration,
            cleanup_advance: Duration,
        ) -> Self {
            self.phase_clock = Some(clock);
            self.prepare_advance = prepare_advance;
            self.cleanup_advance = cleanup_advance;
            self
        }

        fn with_supervision_on_prepare(mut self, trigger: Arc<SupervisionTrigger>) -> Self {
            self.supervision_on_prepare = Some(trigger);
            self
        }
    }

    impl ReloadCandidatePort for RecordingCandidates {
        fn prepare(
            &self,
            _extension_id: &ExtensionId,
            generation: ExtensionProcessGeneration,
            initialize_deadline: Instant,
            cancellation: &dyn CancellationSignal,
        ) -> Result<Box<dyn PreparedReloadCandidate>, ReloadReason> {
            self.trace.lock().unwrap().push("prepare");
            self.prepare_count.fetch_add(1, Ordering::SeqCst);
            self.prepare_deadlines
                .lock()
                .unwrap()
                .push(initialize_deadline);
            if let Some(trigger) = &self.supervision_on_prepare {
                trigger.publish();
            }
            let script = self
                .scripts
                .lock()
                .unwrap()
                .pop_front()
                .expect("one candidate script per reload");
            if let Some(cancellation) = &self.cancel_on_prepare {
                cancellation.cancel();
            }
            if let Some(cancelled) = &self.cancel_registration_on_prepare {
                cancelled.store(true, Ordering::SeqCst);
            }
            self.cancellation_observations
                .lock()
                .unwrap()
                .push(("prepare", cancellation.is_cancelled()));
            if let Some(clock) = &self.phase_clock {
                clock.advance(self.prepare_advance);
                self.phase_remaining
                    .lock()
                    .unwrap()
                    .push(("prepare", clock.remaining(initialize_deadline)));
            }
            match script {
                PrepareScript::Error(reason) => Err(reason),
                PrepareScript::Candidate(spec) => {
                    let spec = *spec;
                    assert_eq!(generation, spec.generation);
                    let owned_generation = make_generation(
                        spec.manifest.clone(),
                        "candidate",
                        spec.build_id.clone(),
                        spec.generation.get(),
                        Arc::clone(&spec.calls),
                        spec.failures,
                    );
                    Ok(Box::new(TestCandidate {
                        manifest: spec.manifest,
                        initialized: spec.initialized,
                        build_id: spec.build_id,
                        generation: spec.generation,
                        alive: spec.alive,
                        owned_generation: Mutex::new(Some(owned_generation)),
                        cleanup_result: spec.cleanup_result,
                        cleanup_count: Arc::clone(&self.cleanup_count),
                        cleanup_deadlines: Arc::clone(&self.cleanup_deadlines),
                        phase_clock: self.phase_clock.clone(),
                        cleanup_advance: self.cleanup_advance,
                        cleanup_remaining: Arc::clone(&self.phase_remaining),
                        registration_dropped: self.registration_dropped.clone(),
                    }))
                }
            }
        }

        fn retire(
            &self,
            generation: ExtensionGeneration,
            cleanup_deadline: Instant,
        ) -> Result<(), ReloadReason> {
            if let Some(dropped) = &self.registration_dropped {
                assert!(
                    !dropped.load(Ordering::SeqCst),
                    "registration guard must outlive synchronous retirement"
                );
            }
            self.trace.lock().unwrap().push("retire");
            if let Some(clock) = &self.phase_clock {
                clock.advance(self.cleanup_advance);
                self.phase_remaining
                    .lock()
                    .unwrap()
                    .push(("retire", clock.remaining(cleanup_deadline)));
            }
            self.retired.lock().unwrap().push((
                generation.build_id().clone(),
                generation.generation(),
                cleanup_deadline,
            ));
            self.retire_result.lock().unwrap().clone()
        }
    }

    struct RecordingEvents {
        trace: Arc<Mutex<Vec<&'static str>>>,
        begin_result: Mutex<Result<ReloadFenceToken, ReloadReason>>,
        catch_up_result: Mutex<Result<(), ReloadReason>>,
        activate_result: Mutex<Result<(), ReloadReason>>,
        abort_count: AtomicUsize,
        catch_up_deadlines: Mutex<Vec<Instant>>,
        activation_deadlines: Mutex<Vec<Instant>>,
        capacities: Mutex<Vec<NonZeroUsize>>,
        stop_on_catch_up: Option<Arc<ExtensionSlot>>,
        queue_registry_on_activate: Option<Arc<ExtensionRegistry>>,
        queued_results: Mutex<Vec<Result<Value, InvokeError>>>,
        commit_on_activate: bool,
        cancel_registration_on_activate: Option<Arc<AtomicBool>>,
        cancel_registration_on_catch_up: Option<Arc<AtomicBool>>,
        cancellation_observations: Arc<Mutex<Vec<(&'static str, bool)>>>,
        phase_clock: Option<Arc<AdvancingClock>>,
        catch_up_advance: Duration,
        activate_advance: Duration,
        phase_remaining: Arc<Mutex<Vec<(&'static str, Duration)>>>,
    }

    impl RecordingEvents {
        fn successful(trace: Arc<Mutex<Vec<&'static str>>>) -> Self {
            Self {
                trace,
                begin_result: Mutex::new(Ok(ReloadFenceToken::new(7))),
                catch_up_result: Mutex::new(Ok(())),
                activate_result: Mutex::new(Ok(())),
                abort_count: AtomicUsize::new(0),
                catch_up_deadlines: Mutex::new(Vec::new()),
                activation_deadlines: Mutex::new(Vec::new()),
                capacities: Mutex::new(Vec::new()),
                stop_on_catch_up: None,
                queue_registry_on_activate: None,
                queued_results: Mutex::new(Vec::new()),
                commit_on_activate: true,
                cancel_registration_on_activate: None,
                cancel_registration_on_catch_up: None,
                cancellation_observations: Arc::new(Mutex::new(Vec::new())),
                phase_clock: None,
                catch_up_advance: Duration::ZERO,
                activate_advance: Duration::ZERO,
                phase_remaining: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn with_phase_timing(
            mut self,
            clock: Arc<AdvancingClock>,
            catch_up_advance: Duration,
            activate_advance: Duration,
        ) -> Self {
            self.phase_clock = Some(clock);
            self.catch_up_advance = catch_up_advance;
            self.activate_advance = activate_advance;
            self
        }
    }

    impl ReloadEventPort for RecordingEvents {
        fn begin(
            &self,
            _extension_id: &ExtensionId,
            _generation: ExtensionProcessGeneration,
            capacity: NonZeroUsize,
        ) -> Result<ReloadFenceToken, ReloadReason> {
            self.trace.lock().unwrap().push("begin");
            self.capacities.lock().unwrap().push(capacity);
            self.begin_result.lock().unwrap().clone()
        }

        fn catch_up(
            &self,
            _fence: ReloadFenceToken,
            _candidate: &dyn PreparedReloadCandidate,
            deadline: Instant,
            cancellation: &dyn CancellationSignal,
        ) -> Result<(), ReloadReason> {
            self.trace.lock().unwrap().push("catch_up");
            self.catch_up_deadlines.lock().unwrap().push(deadline);
            if let Some(slot) = &self.stop_on_catch_up {
                slot.stop();
            }
            if let Some(cancelled) = &self.cancel_registration_on_catch_up {
                cancelled.store(true, Ordering::SeqCst);
            }
            self.cancellation_observations
                .lock()
                .unwrap()
                .push(("catch_up", cancellation.is_cancelled()));
            if let Some(clock) = &self.phase_clock {
                clock.advance(self.catch_up_advance);
                self.phase_remaining
                    .lock()
                    .unwrap()
                    .push(("catch_up", clock.remaining(deadline)));
            }
            self.catch_up_result.lock().unwrap().clone()
        }

        fn activate(
            &self,
            _fence: ReloadFenceToken,
            activation: Arc<ReloadActivation>,
            cancellation: &dyn CancellationSignal,
        ) -> Result<(), ReloadReason> {
            self.trace.lock().unwrap().push("activate");
            self.activation_deadlines
                .lock()
                .unwrap()
                .push(activation.deadline());

            let queued = self.queue_registry_on_activate.as_ref().map(|registry| {
                struct ObservedCancellation {
                    observed: Mutex<Option<mpsc::Sender<()>>>,
                    cancelled: Option<Arc<AtomicBool>>,
                }

                impl CancellationSignal for ObservedCancellation {
                    fn is_cancelled(&self) -> bool {
                        if let Some(sender) = self.observed.lock().unwrap().take() {
                            let _ = sender.send(());
                        }
                        self.cancelled
                            .as_ref()
                            .is_some_and(|cancelled| cancelled.load(Ordering::SeqCst))
                    }
                }

                let (observed_tx, observed_rx) = mpsc::channel();
                let registry = Arc::clone(registry);
                let cancelled = self.cancel_registration_on_activate.clone();
                let queued = thread::spawn(move || {
                    registry.invoke_extension(
                        &ExtensionId::new("reloadable"),
                        "inspect",
                        Value::Null,
                        &ObservedCancellation {
                            observed: Mutex::new(Some(observed_tx)),
                            cancelled,
                        },
                    )
                });
                observed_rx
                    .recv_timeout(Duration::from_secs(1))
                    .expect("queued call must observe paused admission");
                queued
            });

            if let Some(cancelled) = &self.cancel_registration_on_activate {
                cancelled.store(true, Ordering::SeqCst);
            }
            self.cancellation_observations
                .lock()
                .unwrap()
                .push(("activate", cancellation.is_cancelled()));
            if let Some(clock) = &self.phase_clock {
                clock.advance(self.activate_advance);
                self.phase_remaining
                    .lock()
                    .unwrap()
                    .push(("activate", clock.remaining(activation.deadline())));
            }
            if self.cancel_registration_on_activate.is_some() && cancellation.is_cancelled() {
                if let Some(queued) = queued {
                    self.queued_results
                        .lock()
                        .unwrap()
                        .push(queued.join().expect("cancelled queued call must join"));
                    self.trace.lock().unwrap().push("queued_call");
                }
                return Err(ReloadReason::CandidateCrashed);
            }
            let result = self.activate_result.lock().unwrap().clone();
            if self.commit_on_activate {
                let _ = activation.commit();
                if let Some(queued) = queued {
                    self.queued_results
                        .lock()
                        .unwrap()
                        .push(queued.join().expect("queued call thread must join"));
                    self.trace.lock().unwrap().push("queued_call");
                }
            }
            result
        }

        fn abort(&self, _fence: ReloadFenceToken) {
            self.trace.lock().unwrap().push("abort");
            self.abort_count.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct AdvancingClock {
        now: Mutex<Instant>,
        remaining_calls: AtomicUsize,
    }

    impl AdvancingClock {
        fn new(now: Instant) -> Self {
            Self {
                now: Mutex::new(now),
                remaining_calls: AtomicUsize::new(0),
            }
        }

        fn advance(&self, duration: Duration) {
            let mut now = self.now.lock().unwrap();
            *now += duration;
        }
    }

    impl ReloadClock for AdvancingClock {
        fn now(&self) -> Instant {
            *self.now.lock().unwrap()
        }

        fn remaining(&self, deadline: Instant) -> Duration {
            self.remaining_calls.fetch_add(1, Ordering::SeqCst);
            deadline.saturating_duration_since(self.now())
        }
    }

    struct ExhaustedOperationClock(Instant);

    impl ReloadClock for ExhaustedOperationClock {
        fn now(&self) -> Instant {
            self.0
        }

        fn remaining(&self, _deadline: Instant) -> Duration {
            Duration::ZERO
        }
    }

    struct ClosedRegistration;

    impl ReloadRegistration for ClosedRegistration {
        fn register(&self) -> Option<Box<dyn CancellationSignal>> {
            None
        }
    }

    struct RegistrationGuard {
        cancelled: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
    }

    impl CancellationSignal for RegistrationGuard {
        fn is_cancelled(&self) -> bool {
            self.cancelled.load(Ordering::SeqCst)
        }
    }

    impl Drop for RegistrationGuard {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    struct OpenRegistration {
        cancelled: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
        registrations: Arc<AtomicUsize>,
    }

    impl ReloadRegistration for OpenRegistration {
        fn register(&self) -> Option<Box<dyn CancellationSignal>> {
            self.registrations.fetch_add(1, Ordering::SeqCst);
            Some(Box::new(RegistrationGuard {
                cancelled: Arc::clone(&self.cancelled),
                dropped: Arc::clone(&self.dropped),
            }))
        }
    }

    #[derive(Default)]
    struct RecordingObserver {
        events: Mutex<Vec<&'static str>>,
        slot: Option<Arc<ExtensionSlot>>,
        reentry_results: Mutex<Vec<(&'static str, bool)>>,
    }

    impl RecordingObserver {
        fn reentrant(slot: Arc<ExtensionSlot>) -> Self {
            Self {
                events: Mutex::new(Vec::new()),
                slot: Some(slot),
                reentry_results: Mutex::new(Vec::new()),
            }
        }

        fn can_claim_slot(&self) -> bool {
            let Some(slot) = &self.slot else {
                return true;
            };
            for generation in [1, 2] {
                match slot.try_begin_reload(ExtensionProcessGeneration::new(generation)) {
                    Ok(token) => {
                        slot.abort_reload(token);
                        return true;
                    }
                    Err(ExtensionSlotError::GenerationChanged) => {}
                    Err(ExtensionSlotError::ReloadInProgress) => return false,
                    Err(other) => panic!("unexpected observer re-entry result: {other:?}"),
                }
            }
            false
        }
    }

    impl ReloadTransitionObserver for RecordingObserver {
        fn admission_paused(&self, _extension_id: &ExtensionId) {
            self.events.lock().unwrap().push("paused");
            let reentered = self.can_claim_slot();
            self.reentry_results
                .lock()
                .unwrap()
                .push(("paused", reentered));
        }

        fn admission_restored(&self, _extension_id: &ExtensionId) {
            self.events.lock().unwrap().push("restored");
            let reentered = self.can_claim_slot();
            self.reentry_results
                .lock()
                .unwrap()
                .push(("restored", reentered));
        }
    }

    struct DrainSupervisionObserver {
        trigger: Arc<SupervisionTrigger>,
        registry: Arc<ExtensionRegistry>,
        events: Mutex<Vec<&'static str>>,
        queued_results: Mutex<Vec<Result<Value, InvokeError>>>,
    }

    impl ReloadTransitionObserver for DrainSupervisionObserver {
        fn admission_paused(&self, _extension_id: &ExtensionId) {
            struct AdmissionProbe(Mutex<Option<mpsc::Sender<()>>>);

            impl CancellationSignal for AdmissionProbe {
                fn is_cancelled(&self) -> bool {
                    if let Some(sender) = self.0.lock().unwrap().take() {
                        let _ = sender.send(());
                    }
                    false
                }
            }

            self.events.lock().unwrap().push("paused");
            let (observed_tx, observed_rx) = mpsc::channel();
            let registry = Arc::clone(&self.registry);
            let queued = thread::spawn(move || {
                registry.invoke_extension(
                    &ExtensionId::new("reloadable"),
                    "inspect",
                    Value::Null,
                    &AdmissionProbe(Mutex::new(Some(observed_tx))),
                )
            });
            observed_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("queued call reaches paused admission before supervision");
            self.trigger.publish();
            self.queued_results
                .lock()
                .unwrap()
                .push(queued.join().expect("queued call joins after supervision"));
        }

        fn admission_restored(&self, _extension_id: &ExtensionId) {
            self.events.lock().unwrap().push("restored");
        }
    }

    fn configured_bounds() -> ReloadBounds {
        ReloadBounds {
            operation: Duration::from_secs(5),
            initialize: Duration::from_secs(2),
            drain: Duration::from_secs(1),
            event_buffer_capacity: NonZeroUsize::new(8).unwrap(),
        }
    }

    fn candidate_spec() -> CandidateSpec {
        let (manifest, initialized) = base_sources();
        CandidateSpec {
            manifest,
            initialized,
            build_id: build_id(2),
            generation: ExtensionProcessGeneration::new(2),
            alive: true,
            cleanup_result: Ok(()),
            calls: Arc::new(Mutex::new(Vec::new())),
            failures: 0,
        }
    }

    fn running_target(slot: Arc<ExtensionSlot>) -> TargetSpec {
        let (manifest, initialized) = base_sources();
        TargetSpec::Running {
            slot,
            contract: ExtensionContract::from_initialized(&manifest, &initialized).unwrap(),
            build_id: build_id(1),
            generation: ExtensionProcessGeneration::new(1),
            state_owned: false,
        }
    }

    fn supervision_trigger(
        slot: Arc<ExtensionSlot>,
    ) -> (Arc<SupervisionTrigger>, Arc<Mutex<Vec<&'static str>>>) {
        let (manifest, _) = base_sources();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let replacement = make_generation(
            manifest,
            "supervised",
            build_id(1),
            3,
            Arc::clone(&calls),
            0,
        );
        (
            Arc::new(SupervisionTrigger {
                slot,
                expected: ExtensionProcessGeneration::new(1),
                replacement: Mutex::new(Some(replacement)),
                previous: Mutex::new(Vec::new()),
            }),
            calls,
        )
    }

    fn coordinator(
        target: TargetSpec,
        candidates: Arc<RecordingCandidates>,
        events: Arc<RecordingEvents>,
        clock: Arc<AdvancingClock>,
        bounds: Option<ReloadBounds>,
        trace: Arc<Mutex<Vec<&'static str>>>,
    ) -> ReloadCoordinator {
        ReloadCoordinator::new(
            Arc::new(RecordingTargets {
                spec: target,
                trace,
            }),
            candidates,
            events,
            clock,
            bounds,
        )
    }

    fn request() -> ReloadRequest {
        ReloadRequest {
            extension_id: ExtensionId::new("reloadable"),
        }
    }

    fn invoke_label(registry: &ExtensionRegistry) -> Result<Value, InvokeError> {
        registry.invoke_extension(
            &ExtensionId::new("reloadable"),
            "inspect",
            Value::Null,
            &NeverCancelled,
        )
    }

    fn run_failure_reason(reason: ReloadReason) -> ReloadResult {
        let trace = Arc::new(Mutex::new(Vec::new()));
        let (registry, slot, _) = registry_with_generation("active", build_id(1), 1, 0);
        let mut target = running_target(Arc::clone(&slot));
        let mut candidate = candidate_spec();
        let mut prepare = PrepareScript::Candidate(Box::new(candidate.clone()));
        let mut events = RecordingEvents::successful(Arc::clone(&trace));
        let mut registration_closed = false;
        let mut held_reload = None;
        let mut held_call = None;
        let mut bounds = configured_bounds();

        match reason.clone() {
            ReloadReason::UnknownExtension => target = TargetSpec::Unknown,
            ReloadReason::Disabled => target = TargetSpec::Disabled,
            ReloadReason::NotRunning => target = TargetSpec::NotRunning,
            ReloadReason::Unsupported => {
                let (mut manifest, initialized) = base_sources();
                manifest.reload = ReloadPolicy::Unsupported;
                if let TargetSpec::Running { contract, .. } = &mut target {
                    *contract =
                        ExtensionContract::from_initialized(&manifest, &initialized).unwrap();
                }
            }
            ReloadReason::StateOwned => {
                if let TargetSpec::Running { state_owned, .. } = &mut target {
                    *state_owned = true;
                }
            }
            ReloadReason::Quarantined => {
                drop(registry);
                let (quarantined_registry, quarantined_slot, _) = registry_with_generation(
                    "active",
                    build_id(1),
                    1,
                    MAX_CONSECUTIVE_FAILURES as usize,
                );
                for _ in 0..MAX_CONSECUTIVE_FAILURES {
                    assert!(matches!(
                        invoke_label(&quarantined_registry),
                        Err(InvokeError::Fault(ExtensionFault::Crashed { .. }))
                    ));
                }
                target = running_target(quarantined_slot);
                let candidates = Arc::new(RecordingCandidates::new(prepare, Arc::clone(&trace)));
                let events = Arc::new(events);
                let coordinator = coordinator(
                    target,
                    candidates,
                    events,
                    Arc::new(AdvancingClock::new(Instant::now())),
                    Some(bounds),
                    trace,
                );
                return coordinator.reload(&request(), &NeverCancelled).unwrap();
            }
            ReloadReason::ConcurrentReload => {
                held_reload = Some(
                    slot.try_begin_reload(ExtensionProcessGeneration::new(1))
                        .unwrap(),
                );
            }
            ReloadReason::CandidateCrashed
            | ReloadReason::CandidateInitializeFailed
            | ReloadReason::CandidateInitializeTimedOut
            | ReloadReason::MutationDenied => prepare = PrepareScript::Error(reason.clone()),
            ReloadReason::CandidateExited => candidate.alive = false,
            ReloadReason::ContractMismatch(_) => {
                candidate.initialized.tools[0].schema_json = "{".to_owned();
            }
            ReloadReason::EventBufferOverflow => {
                *events.begin_result.lock().unwrap() = Err(reason.clone());
            }
            ReloadReason::DrainDeadlineExceeded => {
                held_call = Some(slot.acquire_call(&NeverCancelled).unwrap());
                bounds.drain = Duration::from_millis(1);
                bounds.operation = Duration::from_millis(20);
            }
            ReloadReason::ActiveGenerationChanged => {
                events.stop_on_catch_up = Some(Arc::clone(&slot));
            }
            ReloadReason::DaemonStopping => registration_closed = true,
            ReloadReason::CleanupFailed => {
                candidate.cleanup_result = Err(ReloadReason::CleanupFailed);
                *events.catch_up_result.lock().unwrap() = Err(ReloadReason::CandidateCrashed);
            }
        }

        if matches!(prepare, PrepareScript::Candidate(_)) {
            prepare = PrepareScript::Candidate(Box::new(candidate));
        }
        let candidates = Arc::new(RecordingCandidates::new(prepare, Arc::clone(&trace)));
        let events = Arc::new(events);
        let mut coordinator = coordinator(
            target,
            Arc::clone(&candidates),
            events,
            Arc::new(AdvancingClock::new(Instant::now())),
            Some(bounds),
            trace,
        );
        if registration_closed {
            coordinator = coordinator.with_registration(Arc::new(ClosedRegistration));
        }
        let result = coordinator.reload(&request(), &NeverCancelled).unwrap();
        drop(held_call);
        if let Some(token) = held_reload {
            slot.abort_reload(token);
        }
        result
    }

    fn tool(name: &str, description: &str, schema: serde_json::Value) -> ToolDecl {
        tool_with_raw_schema(name, description, schema.to_string())
    }

    fn tool_with_raw_schema(
        name: &str,
        description: &str,
        schema_json: impl Into<String>,
    ) -> ToolDecl {
        ToolDecl {
            name: name.to_owned(),
            description: description.to_owned(),
            schema_json: schema_json.into(),
        }
    }

    fn manifest(tools: Vec<ToolDecl>) -> ExtensionManifest {
        ExtensionManifest {
            name: "reloadable".to_owned(),
            version: "1.0.0".to_owned(),
            command: vec![SECRET_PATH.to_owned(), SECRET_ARGV.to_owned()],
            activation: Activation::Lazy,
            reload: ReloadPolicy::Stateless,
            tools: tools.clone(),
            events: EventsSection {
                subscribe: vec![
                    EventKind::FileDeleted.as_wire_name().to_owned(),
                    EventKind::FileIndexed.as_wire_name().to_owned(),
                ],
            },
            capabilities: CapabilitiesSection {
                required: vec![
                    Capability::ReadFile.as_wire_name().to_owned(),
                    Capability::ListFiles.as_wire_name().to_owned(),
                    Capability::ReadFile.as_wire_name().to_owned(),
                ],
            },
        }
    }

    fn initialized(tools: Vec<ToolDecl>) -> InitResult {
        InitResult {
            tools,
            events: vec![
                EventKind::FileChanged.as_wire_name().to_owned(),
                EventKind::FileIndexed.as_wire_name().to_owned(),
                EventKind::FileChanged.as_wire_name().to_owned(),
            ],
            capabilities: vec![Capability::Notify, Capability::Log, Capability::Notify],
        }
    }

    fn base_sources() -> (ExtensionManifest, InitResult) {
        let tools = vec![
            tool(
                "inspect",
                "Inspect the workspace",
                json!({
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                }),
            ),
            tool("status", "Show status", json!({"type": "object"})),
        ];
        (manifest(tools.clone()), initialized(tools))
    }

    fn mismatch_field(error: ContractError) -> ContractField {
        match error {
            ContractError::Mismatch(mismatch) => mismatch.field,
            other => panic!("expected a contract mismatch, got {other:?}"),
        }
    }

    fn assert_confidential(rendered: &str) {
        for secret in [
            SECRET_SCHEMA,
            SECRET_CONTENT,
            SECRET_PATH,
            SECRET_ARGV,
            SECRET_CAPABILITY,
            SECRET_EVENT,
        ] {
            assert!(
                !rendered.contains(secret),
                "confidential value leaked through error metadata: {secret}"
            );
        }
    }

    fn sha256_fingerprint(value: &str) -> String {
        Sha256::digest(value.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn assert_bounded_mismatch_metadata(mismatch: &ContractMismatch) {
        assert!(
            !mismatch.active.is_empty() && !mismatch.candidate.is_empty(),
            "mismatch metadata must identify both compared contract values"
        );
        assert!(mismatch.active.len() <= 128);
        assert!(mismatch.candidate.len() <= 128);
        assert_confidential(&mismatch.active);
        assert_confidential(&mismatch.candidate);
    }

    #[test]
    fn reload_candidate_must_match_active_contract() {
        let (active_manifest, active_initialized) = base_sources();
        let active =
            ExtensionContract::from_initialized(&active_manifest, &active_initialized).unwrap();

        assert_eq!(active.extension_id, ExtensionId::new("reloadable"));
        assert_eq!(active.protocol_version, PROTOCOL_VERSION);
        assert_eq!(active.reload_policy, ReloadPolicy::Stateless);
        assert_eq!(
            active.permissions,
            vec![Capability::ListFiles, Capability::ReadFile]
        );
        assert_eq!(
            active.capabilities,
            vec![Capability::Log, Capability::Notify]
        );
        assert_eq!(
            active.events,
            vec![
                EventKind::FileChanged,
                EventKind::FileDeleted,
                EventKind::FileIndexed,
            ]
        );

        let mut cases = Vec::new();

        let mut candidate = active.clone();
        candidate.extension_id = ExtensionId::new("different");
        cases.push((ContractField::Identity, candidate));

        let mut candidate = active.clone();
        candidate.protocol_version += 1;
        cases.push((ContractField::ProtocolVersion, candidate));

        let mut candidate_manifest = active_manifest.clone();
        candidate_manifest.reload = ReloadPolicy::Unsupported;
        cases.push((
            ContractField::ReloadPolicy,
            ExtensionContract::from_initialized(&candidate_manifest, &active_initialized).unwrap(),
        ));

        let mut candidate_manifest = active_manifest.clone();
        candidate_manifest.capabilities.required =
            vec![Capability::ReadFile.as_wire_name().to_owned()];
        cases.push((
            ContractField::Permissions,
            ExtensionContract::from_initialized(&candidate_manifest, &active_initialized).unwrap(),
        ));

        let mut candidate_initialized = active_initialized.clone();
        candidate_initialized.capabilities = vec![Capability::Log];
        cases.push((
            ContractField::Capabilities,
            ExtensionContract::from_initialized(&active_manifest, &candidate_initialized).unwrap(),
        ));

        let mut candidate_initialized = active_initialized.clone();
        candidate_initialized.events = vec![EventKind::FileIndexed.as_wire_name().to_owned()];
        cases.push((
            ContractField::Events,
            ExtensionContract::from_initialized(&active_manifest, &candidate_initialized).unwrap(),
        ));

        let mut candidate_initialized = active_initialized.clone();
        candidate_initialized.tools.pop();
        cases.push((
            ContractField::ToolSet,
            ExtensionContract::from_initialized(&active_manifest, &candidate_initialized).unwrap(),
        ));

        let mut candidate_initialized = active_initialized.clone();
        candidate_initialized.tools[0].description = SECRET_CONTENT.to_owned();
        cases.push((
            ContractField::ToolDescription,
            ExtensionContract::from_initialized(&active_manifest, &candidate_initialized).unwrap(),
        ));

        let mut candidate_initialized = active_initialized.clone();
        candidate_initialized.tools[0].schema_json =
            json!({"type": "object", "required": ["other"]}).to_string();
        cases.push((
            ContractField::ToolSchema,
            ExtensionContract::from_initialized(&active_manifest, &candidate_initialized).unwrap(),
        ));

        for (expected, candidate) in cases {
            let error = active.compare(&candidate).unwrap_err();
            match error {
                ContractError::Mismatch(mismatch) => {
                    assert_eq!(mismatch.field, expected);
                    assert_bounded_mismatch_metadata(&mismatch);
                    assert_confidential(&format!("{mismatch:?}"));
                }
                other => panic!("expected a contract mismatch, got {other:?}"),
            }
        }
    }

    #[test]
    fn canonical_tool_contract_ignores_only_validation_equivalent_ordering() {
        // These raw strings deliberately retain a different object-member order. The nested
        // `anyOf` additionally proves keyword-aware set handling below the root schema.
        let left_schema = r#"{"type":["string","null"],"required":["beta","alpha"],"enum":["second","first"],"allOf":[{"maxLength":8},{"minLength":1}],"anyOf":[{"pattern":"b"},{"pattern":"a"}],"oneOf":[{"const":"b"},{"const":"a"}],"dependentRequired":{"beta":["delta","gamma"],"alpha":["theta","eta"]},"properties":{"beta":{"type":"string"},"alpha":{"anyOf":[{"const":"b"},{"const":"a"}],"type":"string"}},"prefixItems":[{"type":"string"},{"type":"integer"}],"x-order-bearing":["first","second"]}"#;
        let right_schema = r#"{"x-order-bearing":["first","second"],"prefixItems":[{"type":"string"},{"type":"integer"}],"properties":{"alpha":{"type":"string","anyOf":[{"const":"a"},{"const":"b"}]},"beta":{"type":"string"}},"dependentRequired":{"alpha":["eta","theta"],"beta":["gamma","delta"]},"oneOf":[{"const":"a"},{"const":"b"}],"anyOf":[{"pattern":"a"},{"pattern":"b"}],"allOf":[{"minLength":1},{"maxLength":8}],"enum":["first","second"],"required":["alpha","beta"],"type":["null","string"]}"#;

        let left_tools = vec![
            tool_with_raw_schema("ordered", "Ordered semantics", left_schema),
            tool("other", "Other", json!({"type": "object"})),
        ];
        let right_tools = vec![
            tool("other", "Other", json!({"type": "object"})),
            tool_with_raw_schema("ordered", "Ordered semantics", right_schema),
        ];
        let left = ExtensionContract::from_initialized(
            &manifest(left_tools.clone()),
            &initialized(left_tools),
        )
        .unwrap();
        let right = ExtensionContract::from_initialized(
            &manifest(right_tools.clone()),
            &initialized(right_tools),
        )
        .unwrap();
        assert_eq!(left.compare(&right), Ok(()));

        let mut reversed_prefix_items: serde_json::Value =
            serde_json::from_str(left_schema).unwrap();
        reversed_prefix_items["prefixItems"] = json!([{"type": "integer"}, {"type": "string"}]);

        let mut reversed_unknown_array: serde_json::Value =
            serde_json::from_str(left_schema).unwrap();
        reversed_unknown_array["x-order-bearing"] = json!(["second", "first"]);

        let mut changed_semantic_value: serde_json::Value =
            serde_json::from_str(left_schema).unwrap();
        changed_semantic_value["properties"]["alpha"]["type"] = json!("integer");

        for order_sensitive_schema in [
            reversed_prefix_items,
            reversed_unknown_array,
            changed_semantic_value,
        ] {
            let candidate_tools = vec![
                tool("ordered", "Ordered semantics", order_sensitive_schema),
                tool("other", "Other", json!({"type": "object"})),
            ];
            let candidate = ExtensionContract::from_initialized(
                &manifest(candidate_tools.clone()),
                &initialized(candidate_tools),
            )
            .unwrap();
            assert_eq!(
                mismatch_field(left.compare(&candidate).unwrap_err()),
                ContractField::ToolSchema
            );
        }

        let instance_schema = json!({
            "const": {"required": ["alpha", "beta"]},
            "enum": [
                {"required": ["alpha", "beta"]},
                {"marker": "other"}
            ]
        });
        let instance_tools = vec![tool(
            "instance-values",
            "JSON instance semantics",
            instance_schema.clone(),
        )];
        let instance_contract = ExtensionContract::from_initialized(
            &manifest(instance_tools.clone()),
            &initialized(instance_tools),
        )
        .unwrap();

        let mut reversed_const_value = instance_schema.clone();
        reversed_const_value["const"]["required"] = json!(["beta", "alpha"]);

        let mut reversed_enum_value = instance_schema;
        reversed_enum_value["enum"][0]["required"] = json!(["beta", "alpha"]);

        for order_sensitive_schema in [reversed_const_value, reversed_enum_value] {
            let candidate_tools = vec![tool(
                "instance-values",
                "JSON instance semantics",
                order_sensitive_schema,
            )];
            let candidate = ExtensionContract::from_initialized(
                &manifest(candidate_tools.clone()),
                &initialized(candidate_tools),
            )
            .unwrap();
            assert_eq!(
                mismatch_field(instance_contract.compare(&candidate).unwrap_err()),
                ContractField::ToolSchema
            );
        }
    }

    #[test]
    fn canonical_contract_errors_are_bounded_and_confidential() {
        let _capture_guard = crate::test_support::STDERR_CAPTURE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let sentinel_tool = format!("tool-{}", "t".repeat(300));
        let (base_manifest, base_initialized) = base_sources();

        let mut malformed_initialized = base_initialized.clone();
        malformed_initialized.tools = vec![ToolDecl {
            name: sentinel_tool.clone(),
            description: SECRET_CONTENT.to_owned(),
            schema_json: format!(r#"{{"secret":"{SECRET_SCHEMA}""#),
        }];

        let duplicate_tool = tool(
            &sentinel_tool,
            SECRET_CONTENT,
            json!({"const": SECRET_SCHEMA}),
        );
        let mut duplicate_tool_initialized = base_initialized.clone();
        duplicate_tool_initialized.tools = vec![duplicate_tool.clone(), duplicate_tool];

        let mut unknown_capability_manifest = base_manifest.clone();
        unknown_capability_manifest.capabilities.required = vec![SECRET_CAPABILITY.to_owned()];

        let mut unknown_event_manifest = base_manifest.clone();
        unknown_event_manifest.events.subscribe = vec![SECRET_EVENT.to_owned()];

        let mut unknown_event_initialized = base_initialized.clone();
        unknown_event_initialized.events = vec![SECRET_EVENT.to_owned()];

        let mut stderr = gag::BufferRedirect::stderr().expect("stderr capture must install");
        let malformed_error =
            ExtensionContract::from_initialized(&base_manifest, &malformed_initialized)
                .unwrap_err();
        let duplicate_schema_errors: Vec<_> = [
            (
                "required",
                json!({"required": [SECRET_SCHEMA, SECRET_SCHEMA]}),
            ),
            ("enum", json!({"enum": [SECRET_SCHEMA, SECRET_SCHEMA]})),
            ("type", json!({"type": ["string", "string"]})),
            (
                "dependentRequired",
                json!({"dependentRequired": {"subject": [SECRET_SCHEMA, SECRET_SCHEMA]}}),
            ),
        ]
        .into_iter()
        .map(|(keyword, schema)| {
            let mut initialized = base_initialized.clone();
            initialized.tools = vec![tool(&sentinel_tool, SECRET_CONTENT, schema)];
            let error =
                ExtensionContract::from_initialized(&base_manifest, &initialized).unwrap_err();
            match &error {
                ContractError::DuplicateSchemaValue {
                    tool,
                    keyword: actual,
                } if tool.len() <= 128 && actual == keyword => {}
                other => panic!("expected duplicate {keyword} error, got {other:?}"),
            }
            error
        })
        .collect();
        let errors = [
            malformed_error,
            ExtensionContract::from_initialized(&base_manifest, &duplicate_tool_initialized)
                .unwrap_err(),
            ExtensionContract::from_initialized(&unknown_capability_manifest, &base_initialized)
                .unwrap_err(),
            ExtensionContract::from_initialized(&unknown_event_manifest, &base_initialized)
                .unwrap_err(),
            ExtensionContract::from_initialized(&base_manifest, &unknown_event_initialized)
                .unwrap_err(),
        ];

        assert!(matches!(
            &errors[0],
            ContractError::MalformedSchema { tool } if tool.len() <= 128
        ));
        assert!(matches!(
            &errors[1],
            ContractError::DuplicateTool { tool } if tool.len() <= 128
        ));
        assert!(matches!(
            &errors[2],
            ContractError::UnknownCapability { capability_fingerprint }
                if capability_fingerprint == &sha256_fingerprint(SECRET_CAPABILITY)
        ));
        for error in [&errors[3], &errors[4]] {
            assert!(matches!(
                error,
                ContractError::UnknownEvent { event_fingerprint }
                    if event_fingerprint.as_str() == sha256_fingerprint(SECRET_EVENT)
            ));
        }

        for error in errors.iter().chain(duplicate_schema_errors.iter()) {
            assert_confidential(&format!("{error:?}"));
            assert_confidential(&error.to_string());
        }

        let active =
            ExtensionContract::from_initialized(&base_manifest, &base_initialized).unwrap();
        let mut candidate_initialized = base_initialized.clone();
        candidate_initialized.tools[0].schema_json =
            json!({"const": SECRET_SCHEMA, "content": SECRET_CONTENT}).to_string();
        let candidate =
            ExtensionContract::from_initialized(&base_manifest, &candidate_initialized).unwrap();
        let mismatch = active.compare(&candidate).unwrap_err();
        match &mismatch {
            ContractError::Mismatch(mismatch) => {
                assert_eq!(mismatch.field, ContractField::ToolSchema);
                assert_bounded_mismatch_metadata(mismatch);
            }
            other => panic!("expected schema mismatch, got {other:?}"),
        }
        assert_confidential(&format!("{mismatch:?}"));
        assert_confidential(&mismatch.to_string());

        let mut logs = String::new();
        stderr
            .read_to_string(&mut logs)
            .expect("captured stderr must be readable");
        assert_confidential(&logs);
    }

    #[test]
    fn reload_maps_contract_mismatch_to_restart_required() {
        let mut cases = Vec::new();

        let mut malformed_schema = candidate_spec();
        malformed_schema.initialized.tools[0].schema_json = "{".to_owned();
        cases.push((ContractField::ToolSchema, malformed_schema));

        let mut duplicate_schema_value = candidate_spec();
        duplicate_schema_value.initialized.tools[0].schema_json =
            json!({"type": "object", "required": ["path", "path"]}).to_string();
        cases.push((ContractField::ToolSchema, duplicate_schema_value));

        let mut duplicate_tool = candidate_spec();
        duplicate_tool
            .initialized
            .tools
            .push(duplicate_tool.initialized.tools[0].clone());
        cases.push((ContractField::ToolSet, duplicate_tool));

        let mut unknown_capability = candidate_spec();
        unknown_capability.manifest.capabilities.required = vec![SECRET_CAPABILITY.to_owned()];
        cases.push((ContractField::Permissions, unknown_capability));

        let mut unknown_event = candidate_spec();
        unknown_event.manifest.events.subscribe = vec![SECRET_EVENT.to_owned()];
        cases.push((ContractField::Events, unknown_event));

        for (expected_field, candidate) in cases {
            let trace = Arc::new(Mutex::new(Vec::new()));
            let (_registry, slot, _) = registry_with_generation("active", build_id(1), 1, 0);
            let candidates = Arc::new(RecordingCandidates::new(
                PrepareScript::Candidate(Box::new(candidate)),
                Arc::clone(&trace),
            ));
            let events = Arc::new(RecordingEvents::successful(Arc::clone(&trace)));
            let coordinator = coordinator(
                running_target(slot),
                Arc::clone(&candidates),
                Arc::clone(&events),
                Arc::new(AdvancingClock::new(Instant::now())),
                Some(configured_bounds()),
                trace,
            );

            let result = coordinator.reload(&request(), &NeverCancelled).unwrap();

            assert_eq!(result.status, ReloadStatus::Rejected);
            assert_eq!(
                result.reason,
                Some(ReloadReason::ContractMismatch(expected_field))
            );
            assert!(result.restart_required);
            assert_eq!(result.active_build, Some(build_id(1)));
            assert_eq!(
                result.active_generation,
                Some(ExtensionProcessGeneration::new(1))
            );
            assert_eq!(candidates.cleanup_count.load(Ordering::SeqCst), 1);
            assert_eq!(events.abort_count.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn reload_rejects_ineligible_extension_states() {
        for (target, expected) in [
            (TargetSpec::Unknown, ReloadReason::UnknownExtension),
            (TargetSpec::Disabled, ReloadReason::Disabled),
            (TargetSpec::NotRunning, ReloadReason::NotRunning),
        ] {
            for bounds in [None, Some(configured_bounds())] {
                let trace = Arc::new(Mutex::new(Vec::new()));
                let candidates = Arc::new(RecordingCandidates::new(
                    PrepareScript::Candidate(Box::new(candidate_spec())),
                    Arc::clone(&trace),
                ));
                let events = Arc::new(RecordingEvents::successful(Arc::clone(&trace)));
                let result = coordinator(
                    target.clone(),
                    Arc::clone(&candidates),
                    events,
                    Arc::new(AdvancingClock::new(Instant::now())),
                    bounds,
                    Arc::clone(&trace),
                )
                .reload(&request(), &NeverCancelled)
                .unwrap();
                assert_eq!(result.status, ReloadStatus::Rejected);
                assert_eq!(result.reason.as_ref(), Some(&expected));
                assert_eq!(result.active_build, None);
                assert_eq!(result.active_generation, None);
                assert_eq!(candidates.prepare_count.load(Ordering::SeqCst), 0);
                assert_eq!(*trace.lock().unwrap(), ["inspect"]);
            }
        }

        for (unsupported, state_owned, expected) in [
            (true, false, ReloadReason::Unsupported),
            (false, true, ReloadReason::StateOwned),
        ] {
            let trace = Arc::new(Mutex::new(Vec::new()));
            let (_registry, slot, _) = registry_with_generation("active", build_id(1), 1, 0);
            let (mut manifest, initialized) = base_sources();
            if unsupported {
                manifest.reload = ReloadPolicy::Unsupported;
            }
            let target = TargetSpec::Running {
                slot,
                contract: ExtensionContract::from_initialized(&manifest, &initialized).unwrap(),
                build_id: build_id(1),
                generation: ExtensionProcessGeneration::new(1),
                state_owned,
            };
            let candidates = Arc::new(RecordingCandidates::new(
                PrepareScript::Candidate(Box::new(candidate_spec())),
                Arc::clone(&trace),
            ));
            let result = coordinator(
                target,
                Arc::clone(&candidates),
                Arc::new(RecordingEvents::successful(Arc::clone(&trace))),
                Arc::new(AdvancingClock::new(Instant::now())),
                Some(configured_bounds()),
                trace,
            )
            .reload(&request(), &NeverCancelled)
            .unwrap();
            assert_eq!(result.status, ReloadStatus::Rejected);
            assert_eq!(result.reason, Some(expected));
            assert_eq!(result.active_build, Some(build_id(1)));
            assert_eq!(candidates.prepare_count.load(Ordering::SeqCst), 0);
        }

        let quarantined = run_failure_reason(ReloadReason::Quarantined);
        assert_eq!(quarantined.status, ReloadStatus::Rejected);
        assert_eq!(quarantined.reason, Some(ReloadReason::Quarantined));
        assert_eq!(quarantined.active_build, Some(build_id(1)));
    }

    #[test]
    fn generation_overflow_does_not_claim_a_slot_or_arm_a_fence() {
        let trace = Arc::new(Mutex::new(Vec::new()));
        let (_registry, slot, _) = registry_with_generation("active", build_id(1), u64::MAX, 0);
        let mut target = running_target(Arc::clone(&slot));
        let TargetSpec::Running { generation, .. } = &mut target else {
            unreachable!()
        };
        *generation = ExtensionProcessGeneration::new(u64::MAX);
        let result = coordinator(
            target,
            Arc::new(RecordingCandidates::new(
                PrepareScript::Candidate(Box::new(candidate_spec())),
                Arc::clone(&trace),
            )),
            Arc::new(RecordingEvents::successful(Arc::clone(&trace))),
            Arc::new(AdvancingClock::new(Instant::now())),
            Some(configured_bounds()),
            Arc::clone(&trace),
        )
        .reload(&request(), &NeverCancelled);
        assert!(matches!(
            result,
            Err(ReloadError::Internal {
                phase: ReloadPhase::Prepare
            })
        ));
        assert_eq!(*trace.lock().unwrap(), ["inspect"]);
        let token = slot
            .try_begin_reload(ExtensionProcessGeneration::new(u64::MAX))
            .unwrap();
        slot.abort_reload(token);
    }

    #[test]
    fn concurrent_reload_is_rejected_without_spawning_a_second_candidate() {
        let trace = Arc::new(Mutex::new(Vec::new()));
        let (_registry, slot, _) = registry_with_generation("active", build_id(1), 1, 0);
        let token = slot
            .try_begin_reload(ExtensionProcessGeneration::new(1))
            .unwrap();
        let candidates = Arc::new(RecordingCandidates::new(
            PrepareScript::Candidate(Box::new(candidate_spec())),
            Arc::clone(&trace),
        ));
        let result = coordinator(
            running_target(Arc::clone(&slot)),
            Arc::clone(&candidates),
            Arc::new(RecordingEvents::successful(Arc::clone(&trace))),
            Arc::new(AdvancingClock::new(Instant::now())),
            Some(configured_bounds()),
            trace,
        )
        .reload(&request(), &NeverCancelled)
        .unwrap();
        slot.abort_reload(token);

        assert_eq!(result.status, ReloadStatus::Rejected);
        assert_eq!(result.reason, Some(ReloadReason::ConcurrentReload));
        assert_eq!(result.active_build, Some(build_id(1)));
        assert_eq!(candidates.prepare_count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn reload_requires_explicit_bounds_before_preparing_candidate() {
        let bounds = [
            None,
            Some(ReloadBounds {
                operation: Duration::ZERO,
                ..configured_bounds()
            }),
            Some(ReloadBounds {
                initialize: Duration::ZERO,
                ..configured_bounds()
            }),
            Some(ReloadBounds {
                drain: Duration::ZERO,
                ..configured_bounds()
            }),
        ];

        for bounds in bounds {
            let trace = Arc::new(Mutex::new(Vec::new()));
            let (_registry, slot, _) = registry_with_generation("active", build_id(1), 1, 0);
            let candidates = Arc::new(RecordingCandidates::new(
                PrepareScript::Candidate(Box::new(candidate_spec())),
                Arc::clone(&trace),
            ));
            let events = Arc::new(RecordingEvents::successful(Arc::clone(&trace)));
            let result = coordinator(
                running_target(slot),
                Arc::clone(&candidates),
                Arc::clone(&events),
                Arc::new(AdvancingClock::new(Instant::now())),
                bounds,
                trace,
            )
            .reload(&request(), &NeverCancelled)
            .unwrap();

            assert_eq!(result.status, ReloadStatus::ReloadNotConfigured);
            assert_eq!(result.reason, None);
            assert_eq!(result.active_build, Some(build_id(1)));
            assert_eq!(
                result.active_generation,
                Some(ExtensionProcessGeneration::new(1))
            );
            assert_eq!(candidates.prepare_count.load(Ordering::SeqCst), 0);
            assert!(events.capacities.lock().unwrap().is_empty());
        }

        let trace = Arc::new(Mutex::new(Vec::new()));
        let (_registry, slot, _) = registry_with_generation("active", build_id(1), 1, 0);
        let candidates = Arc::new(RecordingCandidates::new(
            PrepareScript::Candidate(Box::new(candidate_spec())),
            Arc::clone(&trace),
        ));
        let events = Arc::new(RecordingEvents::successful(Arc::clone(&trace)));
        let coordinator = ReloadCoordinator::new(
            Arc::new(RecordingTargets {
                spec: running_target(slot),
                trace,
            }),
            candidates.clone(),
            events.clone(),
            Arc::new(ExhaustedOperationClock(Instant::now())),
            Some(configured_bounds()),
        );

        for _ in 0..2 {
            let result = coordinator.reload(&request(), &NeverCancelled).unwrap();
            assert_eq!(result.status, ReloadStatus::Rejected);
            assert_eq!(
                result.reason,
                Some(ReloadReason::CandidateInitializeTimedOut)
            );
        }
        assert_eq!(candidates.prepare_count.load(Ordering::SeqCst), 0);
        assert_eq!(events.abort_count.load(Ordering::SeqCst), 2);
        assert_eq!(events.capacities.lock().unwrap().len(), 2);
    }

    #[test]
    fn reload_coordinator_constructor_uses_only_declared_ports() {
        let trace = Arc::new(Mutex::new(Vec::new()));
        let candidates = Arc::new(RecordingCandidates::new(
            PrepareScript::Candidate(Box::new(candidate_spec())),
            Arc::clone(&trace),
        ));
        let events = Arc::new(RecordingEvents::successful(Arc::clone(&trace)));
        let result = coordinator(
            TargetSpec::Unknown,
            Arc::clone(&candidates),
            Arc::clone(&events),
            Arc::new(AdvancingClock::new(Instant::now())),
            Some(configured_bounds()),
            Arc::clone(&trace),
        )
        .reload(&request(), &NeverCancelled)
        .unwrap();
        assert_eq!(*trace.lock().unwrap(), vec!["inspect"]);
        assert_eq!(result.reason, Some(ReloadReason::UnknownExtension));
        assert_eq!(candidates.prepare_count.load(Ordering::SeqCst), 0);
        assert_eq!(events.abort_count.load(Ordering::SeqCst), 0);

        let unavailable = ReloadCoordinator::unavailable()
            .reload(&request(), &NeverCancelled)
            .unwrap();
        assert_eq!(unavailable.status, ReloadStatus::Rejected);
        assert_eq!(unavailable.reason, Some(ReloadReason::UnknownExtension));
        assert_eq!(unavailable.active_build, None);
        assert_eq!(unavailable.active_generation, None);
    }

    #[test]
    fn reload_commit_routes_waiters_to_replacement_before_retirement() {
        let trace = Arc::new(Mutex::new(Vec::new()));
        let (registry, slot, calls) = registry_with_generation("active", build_id(1), 1, 0);
        let registry = Arc::new(registry);
        let candidate = candidate_spec();
        let candidate_calls = Arc::clone(&candidate.calls);
        let candidates = Arc::new(RecordingCandidates::new(
            PrepareScript::Candidate(Box::new(candidate)),
            Arc::clone(&trace),
        ));
        let mut events = RecordingEvents::successful(Arc::clone(&trace));
        events.queue_registry_on_activate = Some(Arc::clone(&registry));
        let events = Arc::new(events);
        let result = coordinator(
            running_target(slot),
            Arc::clone(&candidates),
            Arc::clone(&events),
            Arc::new(AdvancingClock::new(Instant::now())),
            Some(configured_bounds()),
            Arc::clone(&trace),
        )
        .reload(&request(), &NeverCancelled)
        .unwrap();

        assert_eq!(result.status, ReloadStatus::Activated);
        assert_eq!(result.active_build, Some(build_id(2)));
        assert_eq!(result.previous_build, Some(build_id(1)));
        assert_eq!(
            result.active_generation,
            Some(ExtensionProcessGeneration::new(2))
        );
        assert_eq!(
            result.previous_generation,
            Some(ExtensionProcessGeneration::new(1))
        );
        assert_eq!(invoke_label(&registry), Ok(json!("candidate")));
        assert_eq!(*calls.lock().unwrap(), Vec::<&'static str>::new());
        assert_eq!(
            *candidate_calls.lock().unwrap(),
            vec!["candidate", "candidate"]
        );
        assert_eq!(
            *events.queued_results.lock().unwrap(),
            vec![Ok(json!("candidate"))]
        );
        let retired = candidates.retired.lock().unwrap();
        assert_eq!(retired.len(), 1);
        assert_eq!(retired[0].0, build_id(1));
        assert_eq!(retired[0].1, ExtensionProcessGeneration::new(1));
        let trace = trace.lock().unwrap();
        let activate = trace.iter().position(|event| *event == "activate").unwrap();
        let queued_call = trace
            .iter()
            .position(|event| *event == "queued_call")
            .unwrap();
        let retire = trace.iter().position(|event| *event == "retire").unwrap();
        assert!(activate < queued_call && queued_call < retire);
        assert_eq!(candidates.cleanup_count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn reload_aborts_when_active_generation_changes_before_commit() {
        let trace = Arc::new(Mutex::new(Vec::new()));
        let (registry, slot, active_calls) = registry_with_generation("active", build_id(1), 1, 0);
        let registry = Arc::new(registry);
        let (trigger, supervised_calls) = supervision_trigger(Arc::clone(&slot));
        let candidates = Arc::new(
            RecordingCandidates::new(
                PrepareScript::Candidate(Box::new(candidate_spec())),
                Arc::clone(&trace),
            )
            .with_supervision_on_prepare(Arc::clone(&trigger)),
        );
        let events = Arc::new(RecordingEvents::successful(Arc::clone(&trace)));
        let result = coordinator(
            running_target(Arc::clone(&slot)),
            Arc::clone(&candidates),
            Arc::clone(&events),
            Arc::new(AdvancingClock::new(Instant::now())),
            Some(configured_bounds()),
            trace,
        )
        .reload(&request(), &NeverCancelled)
        .unwrap();

        assert_eq!(result.status, ReloadStatus::Aborted);
        assert_eq!(result.reason, Some(ReloadReason::ActiveGenerationChanged));
        assert_eq!(result.active_build, Some(build_id(1)));
        assert_eq!(candidates.cleanup_count.load(Ordering::SeqCst), 1);
        assert_eq!(events.abort_count.load(Ordering::SeqCst), 1);
        assert!(active_calls.lock().unwrap().is_empty());
        assert_eq!(invoke_label(&registry), Ok(json!("supervised")));
        assert_eq!(*supervised_calls.lock().unwrap(), vec!["supervised"]);
        assert_eq!(trigger.previous.lock().unwrap().len(), 1);

        let trace = Arc::new(Mutex::new(Vec::new()));
        let (registry, slot, active_calls) = registry_with_generation("active", build_id(1), 1, 0);
        let registry = Arc::new(registry);
        let (trigger, supervised_calls) = supervision_trigger(Arc::clone(&slot));
        let candidate = candidate_spec();
        let candidate_calls = Arc::clone(&candidate.calls);
        let candidates = Arc::new(RecordingCandidates::new(
            PrepareScript::Candidate(Box::new(candidate)),
            Arc::clone(&trace),
        ));
        let events = Arc::new(RecordingEvents::successful(Arc::clone(&trace)));
        let observer = Arc::new(DrainSupervisionObserver {
            trigger: Arc::clone(&trigger),
            registry: Arc::clone(&registry),
            events: Mutex::new(Vec::new()),
            queued_results: Mutex::new(Vec::new()),
        });
        let result = coordinator(
            running_target(slot),
            Arc::clone(&candidates),
            Arc::clone(&events),
            Arc::new(AdvancingClock::new(Instant::now())),
            Some(configured_bounds()),
            trace,
        )
        .with_transition_observer(observer.clone())
        .reload(&request(), &NeverCancelled)
        .unwrap();

        assert_eq!(result.status, ReloadStatus::Aborted);
        assert_eq!(result.reason, Some(ReloadReason::ActiveGenerationChanged));
        assert_eq!(candidates.cleanup_count.load(Ordering::SeqCst), 1);
        assert_eq!(events.abort_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            *observer.queued_results.lock().unwrap(),
            vec![Ok(json!("supervised"))]
        );
        assert_eq!(*observer.events.lock().unwrap(), vec!["paused", "restored"]);
        assert!(active_calls.lock().unwrap().is_empty());
        assert!(candidate_calls.lock().unwrap().is_empty());
        assert_eq!(*supervised_calls.lock().unwrap(), vec!["supervised"]);
        assert_eq!(trigger.previous.lock().unwrap().len(), 1);
    }

    #[test]
    fn activated_replacement_failure_uses_supervision_without_rollback() {
        let workspace = tempfile::tempdir().expect("create supervisor fixture directory");
        let attempts = workspace.path().join("attempts");
        let pids = workspace.path().join("pids");
        let (mut candidate_manifest, initialized) = base_sources();
        let initialized_json = serde_json::to_string(&initialized).unwrap();
        let script = format!(
            r#"
attempt=0
if [ -e "$1" ]; then attempt=$(cat "$1"); fi
attempt=$((attempt + 1))
printf '%s' "$attempt" > "$1"
printf '%s\n' "$$" >> "$2"
if [ "$attempt" -eq 1 ]; then exit 42; fi
read -r initialize
printf '%s\n' '{{"jsonrpc":"2.0","id":0,"result":{{"type":"Initialized","data":{initialized_json}}}}}'
read -r invoke
printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"type":"ToolResult","data":{{"attempt":2}}}}}}'
read -r shutdown
printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"type":"Ack"}}}}'
"#
        );
        candidate_manifest.command = vec![
            "sh".to_owned(),
            "-c".to_owned(),
            script,
            "reload-supervisor".to_owned(),
            attempts.display().to_string(),
            pids.display().to_string(),
        ];
        let (registry, slot, active_calls) = registry_with_generation("active", build_id(1), 1, 0);
        let supervisor = ExtensionSupervisor::new(
            candidate_manifest.clone(),
            supervisor_host_deps(),
            Duration::from_secs(2),
            None,
        )
        .with_reload_supervision(
            Arc::clone(&slot),
            build_id(2),
            ExtensionProcessGeneration::new(2),
        );
        let candidate_generation = ExtensionGeneration::new(
            Box::new(supervisor),
            build_id(2),
            ExtensionProcessGeneration::new(2),
        );
        let candidate = OwnedPreparedCandidate {
            manifest: candidate_manifest,
            initialized,
            build_id: build_id(2),
            generation: ExtensionProcessGeneration::new(2),
            owned_generation: Mutex::new(Some(candidate_generation)),
        };

        let candidates = Arc::new(OwnedCandidateAdapter {
            candidate: Mutex::new(Some(Box::new(candidate))),
            retired: Mutex::new(Vec::new()),
        });
        let (active_manifest, active_initialized) = base_sources();
        let coordinator = ReloadCoordinator::new(
            Arc::new(OwnedTargetAdapter(ReloadTarget {
                slot: Arc::clone(&slot),
                contract: ExtensionContract::from_initialized(
                    &active_manifest,
                    &active_initialized,
                )
                .unwrap(),
                build_id: build_id(1),
                generation: ExtensionProcessGeneration::new(1),
                state_owned: false,
            })),
            candidates.clone(),
            Arc::new(OwnedEventAdapter::new()),
            Arc::new(AdvancingClock::new(Instant::now())),
            Some(configured_bounds()),
        );
        let result = coordinator.reload(&request(), &NeverCancelled).unwrap();

        assert_eq!(result.status, ReloadStatus::Activated);
        assert!(matches!(
            invoke_label(&registry),
            Err(InvokeError::Fault(ExtensionFault::Crashed { .. }))
        ));
        thread::sleep(Duration::from_millis(150));
        assert_eq!(invoke_label(&registry), Ok(json!({"attempt": 2})));
        let supervised_token = slot
            .try_begin_reload(ExtensionProcessGeneration::new(3))
            .expect("the real supervisor must publish a new process generation");
        slot.abort_reload(supervised_token);
        assert_eq!(std::fs::read_to_string(&attempts).unwrap(), "2");
        let process_generations = std::fs::read_to_string(&pids).unwrap();
        let process_generations = process_generations.lines().collect::<Vec<_>>();
        assert_eq!(process_generations.len(), 2);
        assert_ne!(process_generations[0], process_generations[1]);
        assert_eq!(result.active_build, Some(build_id(2)));
        assert_eq!(result.previous_build, Some(build_id(1)));
        assert_eq!(
            result.active_generation,
            Some(ExtensionProcessGeneration::new(2))
        );
        assert_eq!(
            *candidates.retired.lock().unwrap(),
            vec![(build_id(1), ExtensionProcessGeneration::new(1))]
        );
        assert!(active_calls.lock().unwrap().is_empty());

        let slot_weak = Arc::downgrade(&slot);
        drop(coordinator);
        drop(registry);
        drop(slot);
        assert!(
            slot_weak.upgrade().is_none(),
            "reload supervision must not retain its owning slot"
        );
    }

    #[test]
    fn reload_deadline_is_shared_across_prepare_drain_commit_and_cleanup() {
        let start = Instant::now();
        let clock = Arc::new(AdvancingClock::new(start));
        let trace = Arc::new(Mutex::new(Vec::new()));
        let (_registry, slot, _) = registry_with_generation("active", build_id(1), 1, 0);
        let candidates = Arc::new(
            RecordingCandidates::new(
                PrepareScript::Candidate(Box::new(candidate_spec())),
                Arc::clone(&trace),
            )
            .with_phase_timing(
                Arc::clone(&clock),
                Duration::from_secs(1),
                Duration::ZERO,
            ),
        );
        let events = Arc::new(
            RecordingEvents::successful(Arc::clone(&trace)).with_phase_timing(
                Arc::clone(&clock),
                Duration::from_secs(2),
                Duration::from_secs(2),
            ),
        );
        let result = coordinator(
            running_target(slot),
            Arc::clone(&candidates),
            Arc::clone(&events),
            Arc::clone(&clock),
            Some(configured_bounds()),
            trace,
        )
        .reload(&request(), &NeverCancelled)
        .unwrap();
        assert_eq!(result.status, ReloadStatus::Activated);

        let operation_deadline = start + Duration::from_secs(5);
        assert_eq!(
            *candidates.prepare_deadlines.lock().unwrap(),
            vec![start + Duration::from_secs(2)]
        );
        assert!(
            events
                .catch_up_deadlines
                .lock()
                .unwrap()
                .iter()
                .all(|deadline| *deadline <= operation_deadline)
        );
        assert!(
            candidates
                .retired
                .lock()
                .unwrap()
                .iter()
                .all(|(_, _, deadline)| *deadline <= operation_deadline)
        );
        assert_eq!(
            *events.activation_deadlines.lock().unwrap(),
            vec![start + Duration::from_millis(4_100)]
        );
        assert_eq!(
            *candidates.phase_remaining.lock().unwrap(),
            vec![
                ("prepare", Duration::from_secs(1)),
                ("retire", Duration::ZERO),
            ]
        );
        assert_eq!(
            *events.phase_remaining.lock().unwrap(),
            vec![
                ("catch_up", Duration::from_secs(2)),
                ("activate", Duration::ZERO),
            ]
        );
        assert!(clock.remaining_calls.load(Ordering::SeqCst) >= 5);
        assert_eq!(clock.remaining(operation_deadline), Duration::ZERO);
    }

    #[test]
    fn reload_cancellation_aborts_candidate_and_waits_for_cleanup() {
        let cancellation = Arc::new(TestCancellation::default());
        let trace = Arc::new(Mutex::new(Vec::new()));
        let (_registry, slot, _) = registry_with_generation("active", build_id(1), 1, 0);
        let candidates = Arc::new(
            RecordingCandidates::new(
                PrepareScript::Candidate(Box::new(candidate_spec())),
                Arc::clone(&trace),
            )
            .with_cancel_on_prepare(Arc::clone(&cancellation)),
        );
        let events = Arc::new(RecordingEvents::successful(Arc::clone(&trace)));
        let result = coordinator(
            running_target(slot),
            Arc::clone(&candidates),
            Arc::clone(&events),
            Arc::new(AdvancingClock::new(Instant::now())),
            Some(configured_bounds()),
            Arc::clone(&trace),
        )
        .reload(&request(), cancellation.as_ref());

        assert_eq!(result, Err(ReloadError::Cancelled));
        assert_eq!(candidates.cleanup_count.load(Ordering::SeqCst), 1);
        assert_eq!(events.abort_count.load(Ordering::SeqCst), 1);
        let trace = trace.lock().unwrap();
        assert_eq!(trace.last(), Some(&"abort"));
    }

    #[test]
    fn reload_activation_lost_acknowledgement_preserves_the_switch_decision() {
        let trace = Arc::new(Mutex::new(Vec::new()));
        let (registry, slot, _) = registry_with_generation("active", build_id(1), 1, 0);
        let candidates = Arc::new(RecordingCandidates::new(
            PrepareScript::Candidate(Box::new(candidate_spec())),
            Arc::clone(&trace),
        ));
        let mut events = RecordingEvents::successful(Arc::clone(&trace));
        events.commit_on_activate = false;
        let events = Arc::new(events);
        let result = coordinator(
            running_target(slot),
            Arc::clone(&candidates),
            Arc::clone(&events),
            Arc::new(AdvancingClock::new(Instant::now())),
            Some(configured_bounds()),
            Arc::clone(&trace),
        )
        .reload(&request(), &NeverCancelled);

        assert_eq!(
            result,
            Err(ReloadError::Internal {
                phase: ReloadPhase::Commit
            })
        );
        assert_eq!(invoke_label(&registry), Ok(json!("active")));
        assert_eq!(candidates.cleanup_count.load(Ordering::SeqCst), 1);
        assert_eq!(events.abort_count.load(Ordering::SeqCst), 1);

        let trace = Arc::new(Mutex::new(Vec::new()));
        let (registry, slot, _) = registry_with_generation("active", build_id(1), 1, 0);
        let candidates = Arc::new(RecordingCandidates::new(
            PrepareScript::Candidate(Box::new(candidate_spec())),
            Arc::clone(&trace),
        ));
        let events = Arc::new(RecordingEvents::successful(Arc::clone(&trace)));
        *events.activate_result.lock().unwrap() = Err(ReloadReason::CandidateCrashed);
        let result = coordinator(
            running_target(slot),
            Arc::clone(&candidates),
            events,
            Arc::new(AdvancingClock::new(Instant::now())),
            Some(configured_bounds()),
            trace,
        )
        .reload(&request(), &NeverCancelled)
        .unwrap();

        assert_eq!(result.status, ReloadStatus::Activated);
        assert_eq!(result.active_build, Some(build_id(2)));
        assert_eq!(invoke_label(&registry), Ok(json!("candidate")));
        assert_eq!(candidates.retired.lock().unwrap().len(), 1);
        assert_eq!(candidates.cleanup_count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn reload_registration_cancellation_and_transition_observation_span_cleanup() {
        let trace = Arc::new(Mutex::new(Vec::new()));
        let (_registry, slot, _) = registry_with_generation("active", build_id(1), 1, 0);
        let cancelled = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let registrations = Arc::new(AtomicUsize::new(0));
        let candidates = Arc::new(
            RecordingCandidates::new(
                PrepareScript::Candidate(Box::new(candidate_spec())),
                Arc::clone(&trace),
            )
            .with_registration_drop_probe(Arc::clone(&dropped)),
        );
        let observer = Arc::new(RecordingObserver::reentrant(Arc::clone(&slot)));
        let successful_coordinator = coordinator(
            running_target(slot),
            Arc::clone(&candidates),
            Arc::new(RecordingEvents::successful(Arc::clone(&trace))),
            Arc::new(AdvancingClock::new(Instant::now())),
            Some(configured_bounds()),
            trace,
        )
        .with_registration(Arc::new(OpenRegistration {
            cancelled: Arc::clone(&cancelled),
            dropped: Arc::clone(&dropped),
            registrations: Arc::clone(&registrations),
        }))
        .with_transition_observer(observer.clone());

        let result = successful_coordinator
            .reload(&request(), &NeverCancelled)
            .unwrap();

        assert_eq!(result.status, ReloadStatus::Activated);
        assert_eq!(registrations.load(Ordering::SeqCst), 1);
        assert!(dropped.load(Ordering::SeqCst));
        assert_eq!(*observer.events.lock().unwrap(), vec!["paused", "restored"]);
        assert_eq!(
            *observer.reentry_results.lock().unwrap(),
            vec![("paused", false), ("restored", true)]
        );

        let trace = Arc::new(Mutex::new(Vec::new()));
        let (_registry, slot, _) = registry_with_generation("active", build_id(1), 1, 0);
        let cancelled = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let registrations = Arc::new(AtomicUsize::new(0));
        let candidates = Arc::new(
            RecordingCandidates::new(
                PrepareScript::Candidate(Box::new(candidate_spec())),
                Arc::clone(&trace),
            )
            .with_registration_cancel_on_prepare(Arc::clone(&cancelled))
            .with_registration_drop_probe(Arc::clone(&dropped)),
        );
        let events = Arc::new(RecordingEvents::successful(Arc::clone(&trace)));
        let prepare_coordinator = coordinator(
            running_target(slot),
            Arc::clone(&candidates),
            Arc::clone(&events),
            Arc::new(AdvancingClock::new(Instant::now())),
            Some(configured_bounds()),
            trace,
        )
        .with_registration(Arc::new(OpenRegistration {
            cancelled,
            dropped: Arc::clone(&dropped),
            registrations: Arc::clone(&registrations),
        }));

        assert_eq!(
            prepare_coordinator.reload(&request(), &NeverCancelled),
            Err(ReloadError::Cancelled)
        );
        assert_eq!(
            *candidates.cancellation_observations.lock().unwrap(),
            vec![("prepare", true)]
        );
        assert_eq!(candidates.cleanup_count.load(Ordering::SeqCst), 1);
        assert_eq!(events.abort_count.load(Ordering::SeqCst), 1);
        assert!(dropped.load(Ordering::SeqCst));

        let trace = Arc::new(Mutex::new(Vec::new()));
        let (_registry, slot, _) = registry_with_generation("active", build_id(1), 1, 0);
        let cancelled = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let registrations = Arc::new(AtomicUsize::new(0));
        let candidates = Arc::new(
            RecordingCandidates::new(
                PrepareScript::Candidate(Box::new(candidate_spec())),
                Arc::clone(&trace),
            )
            .with_registration_drop_probe(Arc::clone(&dropped)),
        );
        let mut events = RecordingEvents::successful(Arc::clone(&trace));
        events.cancel_registration_on_catch_up = Some(Arc::clone(&cancelled));
        let events = Arc::new(events);
        let catch_up_coordinator = coordinator(
            running_target(slot),
            Arc::clone(&candidates),
            Arc::clone(&events),
            Arc::new(AdvancingClock::new(Instant::now())),
            Some(configured_bounds()),
            trace,
        )
        .with_registration(Arc::new(OpenRegistration {
            cancelled,
            dropped: Arc::clone(&dropped),
            registrations: Arc::clone(&registrations),
        }));

        assert_eq!(
            catch_up_coordinator.reload(&request(), &NeverCancelled),
            Err(ReloadError::Cancelled)
        );
        assert_eq!(
            *events.cancellation_observations.lock().unwrap(),
            vec![("catch_up", true)]
        );
        assert_eq!(candidates.cleanup_count.load(Ordering::SeqCst), 1);
        assert_eq!(events.abort_count.load(Ordering::SeqCst), 1);
        assert!(dropped.load(Ordering::SeqCst));

        let trace = Arc::new(Mutex::new(Vec::new()));
        let (registry, slot, _) = registry_with_generation("active", build_id(1), 1, 0);
        let registry = Arc::new(registry);
        let cancelled = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let candidates = Arc::new(RecordingCandidates::new(
            PrepareScript::Candidate(Box::new(candidate_spec())),
            Arc::clone(&trace),
        ));
        let mut events = RecordingEvents::successful(Arc::clone(&trace));
        events.cancel_registration_on_activate = Some(Arc::clone(&cancelled));
        events.queue_registry_on_activate = Some(registry);
        let events = Arc::new(events);
        let observer = Arc::new(RecordingObserver::reentrant(Arc::clone(&slot)));
        let coordinator = coordinator(
            running_target(slot),
            Arc::clone(&candidates),
            Arc::clone(&events),
            Arc::new(AdvancingClock::new(Instant::now())),
            Some(configured_bounds()),
            trace,
        )
        .with_registration(Arc::new(OpenRegistration {
            cancelled,
            dropped: Arc::clone(&dropped),
            registrations,
        }))
        .with_transition_observer(observer.clone());

        assert_eq!(
            coordinator.reload(&request(), &NeverCancelled),
            Err(ReloadError::Cancelled)
        );
        assert_eq!(candidates.cleanup_count.load(Ordering::SeqCst), 1);
        assert_eq!(events.abort_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            *events.queued_results.lock().unwrap(),
            vec![Err(InvokeError::Cancelled)]
        );
        assert_eq!(
            *events.cancellation_observations.lock().unwrap(),
            vec![("catch_up", false), ("activate", true)]
        );
        assert!(dropped.load(Ordering::SeqCst));
        assert_eq!(*observer.events.lock().unwrap(), vec!["paused", "restored"]);
        assert_eq!(
            *observer.reentry_results.lock().unwrap(),
            vec![("paused", false), ("restored", true)]
        );
    }

    #[test]
    fn reload_failure_paths_map_every_typed_reason() {
        let cases = [
            (
                ReloadReason::UnknownExtension,
                ReloadStatus::Rejected,
                false,
            ),
            (ReloadReason::Disabled, ReloadStatus::Rejected, false),
            (ReloadReason::Quarantined, ReloadStatus::Rejected, false),
            (ReloadReason::Unsupported, ReloadStatus::Rejected, false),
            (ReloadReason::NotRunning, ReloadStatus::Rejected, false),
            (ReloadReason::StateOwned, ReloadStatus::Rejected, false),
            (
                ReloadReason::ConcurrentReload,
                ReloadStatus::Rejected,
                false,
            ),
            (
                ReloadReason::CandidateCrashed,
                ReloadStatus::Rejected,
                false,
            ),
            (
                ReloadReason::CandidateInitializeFailed,
                ReloadStatus::Rejected,
                false,
            ),
            (
                ReloadReason::CandidateInitializeTimedOut,
                ReloadStatus::Rejected,
                false,
            ),
            (ReloadReason::CandidateExited, ReloadStatus::Rejected, false),
            (
                ReloadReason::ContractMismatch(ContractField::ToolSchema),
                ReloadStatus::Rejected,
                true,
            ),
            (ReloadReason::MutationDenied, ReloadStatus::Rejected, false),
            (
                ReloadReason::EventBufferOverflow,
                ReloadStatus::Aborted,
                false,
            ),
            (
                ReloadReason::DrainDeadlineExceeded,
                ReloadStatus::Aborted,
                false,
            ),
            (
                ReloadReason::ActiveGenerationChanged,
                ReloadStatus::Aborted,
                false,
            ),
            (ReloadReason::DaemonStopping, ReloadStatus::Aborted, false),
            (ReloadReason::CleanupFailed, ReloadStatus::Aborted, false),
        ];

        for (reason, status, restart_required) in cases {
            let result = run_failure_reason(reason.clone());
            assert_eq!(result.status, status, "status for {reason:?}");
            assert_eq!(result.reason, Some(reason.clone()), "reason for {reason:?}");
            assert_eq!(
                result.restart_required, restart_required,
                "restart flag for {reason:?}"
            );
            if matches!(
                reason,
                ReloadReason::UnknownExtension | ReloadReason::Disabled | ReloadReason::NotRunning
            ) {
                assert_eq!(result.active_build, None);
                assert_eq!(result.active_generation, None);
            } else {
                assert_eq!(result.active_build, Some(build_id(1)));
                assert_eq!(
                    result.active_generation,
                    Some(ExtensionProcessGeneration::new(1))
                );
            }
            assert_eq!(result.previous_build, None);
            assert_eq!(result.previous_generation, None);
        }

        let trace = Arc::new(Mutex::new(Vec::new()));
        let (_registry, slot, _) = registry_with_generation("active", build_id(1), 1, 0);
        let candidates = Arc::new(RecordingCandidates::new(
            PrepareScript::Candidate(Box::new(candidate_spec())),
            Arc::clone(&trace),
        ));
        *candidates.retire_result.lock().unwrap() = Err(ReloadReason::CleanupFailed);
        let result = coordinator(
            running_target(slot),
            candidates,
            Arc::new(RecordingEvents::successful(Arc::clone(&trace))),
            Arc::new(AdvancingClock::new(Instant::now())),
            Some(configured_bounds()),
            trace,
        )
        .reload(&request(), &NeverCancelled)
        .unwrap();
        assert_eq!(result.status, ReloadStatus::Activated);
        assert_eq!(result.reason, Some(ReloadReason::CleanupFailed));
        assert_eq!(result.active_build, Some(build_id(2)));
        assert_eq!(result.previous_build, Some(build_id(1)));
        assert!(!result.restart_required);
    }
}
