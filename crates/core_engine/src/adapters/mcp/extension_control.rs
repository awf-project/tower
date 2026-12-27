use std::sync::Arc;

use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

use crate::adapters::mcp::ToolError;
use crate::application::extension_reload::{
    ContractField, ReloadCoordinator, ReloadError, ReloadPhase, ReloadReason, ReloadRequest,
    ReloadResult, ReloadStatus,
};
use crate::domain::CancellationSignal;
use crate::domain::extension_host::ExtensionId;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionReloadParams {
    pub extension: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionReloadOutcome {
    Activated,
    Rejected,
    Aborted,
    ReloadNotConfigured,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionReloadReasonCode {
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
    ContractMismatch,
    MutationDenied,
    EventBufferOverflow,
    DrainDeadlineExceeded,
    ActiveGenerationChanged,
    DaemonStopping,
    CleanupFailed,
}

#[derive(Debug)]
pub struct ExtensionReloadReason {
    pub code: ExtensionReloadReasonCode,
    pub field: Option<ContractField>,
}

impl Serialize for ExtensionReloadReason {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("ExtensionReloadReason", 2)?;
        state.serialize_field("code", &self.code)?;
        state.serialize_field("field", &self.field.map(contract_field_name))?;
        state.end()
    }
}

#[derive(Debug, Serialize)]
pub struct ExtensionReloadResponse {
    pub outcome: ExtensionReloadOutcome,
    pub extension: String,
    pub active_build: Option<String>,
    pub previous_build: Option<String>,
    pub active_generation: Option<String>,
    pub previous_generation: Option<String>,
    pub reason: Option<ExtensionReloadReason>,
    pub restart_required: bool,
}

#[allow(dead_code)]
pub(crate) fn call_extension_reload(
    coordinator: &Arc<ReloadCoordinator>,
    args: Value,
    cancellation: &dyn CancellationSignal,
) -> Result<Value, ToolError> {
    let params: ExtensionReloadParams = serde_json::from_value(args)
        .map_err(|_| ToolError::InvalidArgs("invalid extension reload arguments".to_owned()))?;
    if params.extension.is_empty() {
        return Err(ToolError::InvalidArgs(
            "extension must not be empty".to_owned(),
        ));
    }

    let request = ReloadRequest {
        extension_id: ExtensionId::new(params.extension),
    };
    let result = coordinator
        .reload(&request, cancellation)
        .map_err(map_reload_error)?;
    serde_json::to_value(map_reload_result(result)).map_err(|_| {
        ToolError::ExecutionFailed("extension reload response serialization failed".to_owned())
    })
}

fn map_reload_result(result: ReloadResult) -> ExtensionReloadResponse {
    ExtensionReloadResponse {
        outcome: match result.status {
            ReloadStatus::Activated => ExtensionReloadOutcome::Activated,
            ReloadStatus::Rejected => ExtensionReloadOutcome::Rejected,
            ReloadStatus::Aborted => ExtensionReloadOutcome::Aborted,
            ReloadStatus::ReloadNotConfigured => ExtensionReloadOutcome::ReloadNotConfigured,
        },
        extension: result.extension_id.to_string(),
        active_build: result.active_build.map(|build| build.to_string()),
        previous_build: result.previous_build.map(|build| build.to_string()),
        active_generation: result
            .active_generation
            .map(|generation| generation.to_string()),
        previous_generation: result
            .previous_generation
            .map(|generation| generation.to_string()),
        reason: result.reason.map(map_reload_reason),
        restart_required: result.restart_required,
    }
}

fn map_reload_reason(reason: ReloadReason) -> ExtensionReloadReason {
    let (code, field) = match reason {
        ReloadReason::UnknownExtension => (ExtensionReloadReasonCode::UnknownExtension, None),
        ReloadReason::Disabled => (ExtensionReloadReasonCode::Disabled, None),
        ReloadReason::Quarantined => (ExtensionReloadReasonCode::Quarantined, None),
        ReloadReason::Unsupported => (ExtensionReloadReasonCode::Unsupported, None),
        ReloadReason::NotRunning => (ExtensionReloadReasonCode::NotRunning, None),
        ReloadReason::StateOwned => (ExtensionReloadReasonCode::StateOwned, None),
        ReloadReason::ConcurrentReload => (ExtensionReloadReasonCode::ConcurrentReload, None),
        ReloadReason::CandidateCrashed => (ExtensionReloadReasonCode::CandidateCrashed, None),
        ReloadReason::CandidateInitializeFailed => {
            (ExtensionReloadReasonCode::CandidateInitializeFailed, None)
        }
        ReloadReason::CandidateInitializeTimedOut => {
            (ExtensionReloadReasonCode::CandidateInitializeTimedOut, None)
        }
        ReloadReason::CandidateExited => (ExtensionReloadReasonCode::CandidateExited, None),
        ReloadReason::ContractMismatch(field) => {
            (ExtensionReloadReasonCode::ContractMismatch, Some(field))
        }
        ReloadReason::MutationDenied => (ExtensionReloadReasonCode::MutationDenied, None),
        ReloadReason::EventBufferOverflow => (ExtensionReloadReasonCode::EventBufferOverflow, None),
        ReloadReason::DrainDeadlineExceeded => {
            (ExtensionReloadReasonCode::DrainDeadlineExceeded, None)
        }
        ReloadReason::ActiveGenerationChanged => {
            (ExtensionReloadReasonCode::ActiveGenerationChanged, None)
        }
        ReloadReason::DaemonStopping => (ExtensionReloadReasonCode::DaemonStopping, None),
        ReloadReason::CleanupFailed => (ExtensionReloadReasonCode::CleanupFailed, None),
    };
    ExtensionReloadReason { code, field }
}

fn map_reload_error(error: ReloadError) -> ToolError {
    match error {
        ReloadError::Cancelled => ToolError::Cancelled,
        ReloadError::Internal { phase } => ToolError::ExecutionFailed(format!(
            "extension reload failed during {}",
            reload_phase_name(phase)
        )),
    }
}

fn reload_phase_name(phase: ReloadPhase) -> &'static str {
    match phase {
        ReloadPhase::Inspect => "inspect",
        ReloadPhase::Fence => "fence",
        ReloadPhase::Prepare => "prepare",
        ReloadPhase::Validate => "validate",
        ReloadPhase::Drain => "drain",
        ReloadPhase::Commit => "commit",
        ReloadPhase::Cleanup => "cleanup",
    }
}

fn contract_field_name(field: ContractField) -> &'static str {
    match field {
        ContractField::Identity => "identity",
        ContractField::ProtocolVersion => "protocol_version",
        ContractField::ReloadPolicy => "reload_policy",
        ContractField::Permissions => "permissions",
        ContractField::Capabilities => "capabilities",
        ContractField::Events => "events",
        ContractField::ToolSet => "tool_set",
        ContractField::ToolDescription => "tool_description",
        ContractField::ToolSchema => "tool_schema",
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::num::NonZeroUsize;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use extension_protocol::manifest::{CapabilitiesSection, EventsSection};
    use extension_protocol::{
        Activation, Event, ExtensionFault, ExtensionManifest, InitResult, ReloadPolicy, ToolDecl,
    };
    use serde_json::{Value, json};

    use crate::application::extension_reload::{
        ContractField, ExtensionContract, PreparedReloadCandidate, ReloadActivation, ReloadBounds,
        ReloadCandidatePort, ReloadClock, ReloadEventPort, ReloadFenceToken, ReloadReason,
        ReloadTarget, ReloadTargetPort, ReloadTargetState,
    };
    use crate::domain::extension_host::{
        CancellationSignal, ExtensionBuildId, ExtensionCallError, ExtensionGeneration, ExtensionId,
        ExtensionInstance, ExtensionProcessGeneration, ExtensionRegistry, NeverCancelled,
    };
    use crate::ports::ExtensionHostPort;

    use super::*;

    const EXTENSION: &str = "reloadable";
    const SECRET_REQUEST: &str = "PRIVATE_REQUEST_SENTINEL";
    const SECRET_CONTENT: &str = "PRIVATE_WORKSPACE_CONTENT_SENTINEL";
    const SECRET_PATH: &str = "/private/workspace/PRIVATE_PATH_SENTINEL";
    const SECRET_ARGV: &str = "--token=PRIVATE_ARGV_SENTINEL";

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

    struct TestExtension {
        manifest: ExtensionManifest,
        initialized: InitResult,
    }

    impl ExtensionInstance for TestExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn initialized_contract_source(&self) -> Option<(ExtensionManifest, InitResult)> {
            Some((self.manifest.clone(), self.initialized.clone()))
        }

        fn call_tool(
            &mut self,
            _name: &str,
            _params: Value,
            _cancellation: &dyn CancellationSignal,
        ) -> Result<Value, ExtensionCallError> {
            Ok(Value::Null)
        }

        fn deliver_event(&mut self, _event: Event) -> Result<(), ExtensionFault> {
            Ok(())
        }

        fn shutdown(&mut self) {}
    }

    fn sources(reload: ReloadPolicy) -> (ExtensionManifest, InitResult) {
        let tools = vec![ToolDecl {
            name: "inspect".to_owned(),
            description: SECRET_CONTENT.to_owned(),
            schema_json: json!({
                "type": "object",
                "description": SECRET_CONTENT,
                "properties": {"path": {"type": "string"}}
            })
            .to_string(),
        }];
        (
            ExtensionManifest {
                name: EXTENSION.to_owned(),
                version: "1.0.0".to_owned(),
                command: vec![SECRET_PATH.to_owned(), SECRET_ARGV.to_owned()],
                activation: Activation::Lazy,
                reload,
                tools: tools.clone(),
                events: EventsSection { subscribe: vec![] },
                capabilities: CapabilitiesSection { required: vec![] },
            },
            InitResult {
                tools,
                events: vec![],
                capabilities: vec![],
            },
        )
    }

    fn build_id(byte: u8) -> ExtensionBuildId {
        ExtensionBuildId::from_digest([byte; 32])
    }

    fn generation(
        manifest: ExtensionManifest,
        initialized: InitResult,
        build: ExtensionBuildId,
        generation: u64,
    ) -> ExtensionGeneration {
        ExtensionGeneration::new(
            Box::new(TestExtension {
                manifest,
                initialized,
            }),
            build,
            ExtensionProcessGeneration::new(generation),
        )
    }

    enum TargetSpec {
        Unknown,
        Running {
            slot: Arc<crate::domain::extension_host::ExtensionSlot>,
            contract: ExtensionContract,
            state_owned: bool,
        },
    }

    struct TestTargets {
        spec: TargetSpec,
        calls: Arc<AtomicUsize>,
        _registry: Option<ExtensionRegistry>,
    }

    impl ReloadTargetPort for TestTargets {
        fn inspect(&self, _extension_id: &ExtensionId) -> ReloadTargetState {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match &self.spec {
                TargetSpec::Unknown => ReloadTargetState::Unknown,
                TargetSpec::Running {
                    slot,
                    contract,
                    state_owned,
                } => ReloadTargetState::Running(ReloadTarget {
                    slot: Arc::clone(slot),
                    contract: contract.clone(),
                    build_id: build_id(0x0a),
                    generation: ExtensionProcessGeneration::new(1),
                    state_owned: *state_owned,
                }),
            }
        }
    }

    type CandidateFactory = Box<
        dyn FnOnce() -> Result<Box<dyn PreparedReloadCandidate>, ReloadReason> + Send + 'static,
    >;

    struct TestCandidates {
        factory: Mutex<Option<CandidateFactory>>,
    }

    impl ReloadCandidatePort for TestCandidates {
        fn prepare(
            &self,
            _extension_id: &ExtensionId,
            _generation: ExtensionProcessGeneration,
            _initialize_deadline: Instant,
            _cancellation: &dyn CancellationSignal,
        ) -> Result<Box<dyn PreparedReloadCandidate>, ReloadReason> {
            self.factory
                .lock()
                .unwrap()
                .take()
                .expect("one candidate factory per reload")()
        }

        fn retire(
            &self,
            _generation: ExtensionGeneration,
            _cleanup_deadline: Instant,
        ) -> Result<(), ReloadReason> {
            Ok(())
        }
    }

    struct TestCandidate {
        manifest: ExtensionManifest,
        initialized: InitResult,
        build_id: ExtensionBuildId,
        generation: ExtensionProcessGeneration,
        owned_generation: Mutex<Option<ExtensionGeneration>>,
        cleanup_started: Option<mpsc::Sender<()>>,
        cleanup_release: Option<mpsc::Receiver<()>>,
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
                .expect("candidate generation must exist before activation")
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
                .expect("candidate converts exactly once")
        }

        fn cleanup(self: Box<Self>, _cleanup_deadline: Instant) -> Result<(), ReloadReason> {
            if let Some(started) = self.cleanup_started {
                started.send(()).unwrap();
            }
            if let Some(release) = self.cleanup_release {
                release.recv().unwrap();
            }
            Ok(())
        }
    }

    fn candidate(
        cleanup_started: Option<mpsc::Sender<()>>,
        cleanup_release: Option<mpsc::Receiver<()>>,
    ) -> TestCandidate {
        let (manifest, initialized) = sources(ReloadPolicy::Stateless);
        TestCandidate {
            owned_generation: Mutex::new(Some(generation(
                manifest.clone(),
                initialized.clone(),
                build_id(0x0b),
                2,
            ))),
            manifest,
            initialized,
            build_id: build_id(0x0b),
            generation: ExtensionProcessGeneration::new(2),
            cleanup_started,
            cleanup_release,
        }
    }

    enum EventMode {
        Commit,
        BeginError(ReloadReason),
        ReturnWithoutCommit,
    }

    struct TestEvents(EventMode);

    impl ReloadEventPort for TestEvents {
        fn begin(
            &self,
            _extension_id: &ExtensionId,
            _generation: ExtensionProcessGeneration,
            _capacity: NonZeroUsize,
        ) -> Result<ReloadFenceToken, ReloadReason> {
            match &self.0 {
                EventMode::BeginError(reason) => Err(reason.clone()),
                EventMode::Commit | EventMode::ReturnWithoutCommit => Ok(ReloadFenceToken::new(1)),
            }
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
            activation: Arc<ReloadActivation>,
            _cancellation: &dyn CancellationSignal,
        ) -> Result<(), ReloadReason> {
            if matches!(self.0, EventMode::Commit) {
                activation.commit().expect("test activation must commit");
            }
            Ok(())
        }

        fn abort(&self, _fence: ReloadFenceToken) {}
    }

    struct FixedClock(Instant);

    impl ReloadClock for FixedClock {
        fn now(&self) -> Instant {
            self.0
        }

        fn remaining(&self, deadline: Instant) -> Duration {
            deadline.saturating_duration_since(self.0)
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

    fn target(
        reload: ReloadPolicy,
        state_owned: bool,
    ) -> (Arc<dyn ReloadTargetPort>, Arc<AtomicUsize>) {
        let (manifest, initialized) = sources(reload);
        let contract = ExtensionContract::from_initialized(&manifest, &initialized).unwrap();
        let mut registry = ExtensionRegistry::new();
        registry
            .register_generation(generation(manifest, initialized, build_id(0x0a), 1))
            .unwrap();
        let slot = registry
            .extension_slot(&ExtensionId::new(EXTENSION))
            .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(TestTargets {
                spec: TargetSpec::Running {
                    slot,
                    contract,
                    state_owned,
                },
                calls: Arc::clone(&calls),
                _registry: Some(registry),
            }),
            calls,
        )
    }

    fn coordinator(
        factory: CandidateFactory,
        event_mode: EventMode,
        bounds: Option<ReloadBounds>,
    ) -> Arc<ReloadCoordinator> {
        let (targets, _) = target(ReloadPolicy::Stateless, false);
        Arc::new(ReloadCoordinator::new(
            targets,
            Arc::new(TestCandidates {
                factory: Mutex::new(Some(factory)),
            }),
            Arc::new(TestEvents(event_mode)),
            Arc::new(FixedClock(Instant::now())),
            bounds,
        ))
    }

    fn error_coordinator(reason: ReloadReason) -> Arc<ReloadCoordinator> {
        coordinator(
            Box::new(move || Err(reason)),
            EventMode::Commit,
            Some(configured_bounds()),
        )
    }

    fn assert_private_values_absent(rendered: &str) {
        for secret in [SECRET_REQUEST, SECRET_CONTENT, SECRET_PATH, SECRET_ARGV] {
            assert!(!rendered.contains(secret), "private value leaked: {secret}");
        }
    }

    #[test]
    fn reload_result_reports_active_build_and_outcome() {
        let _capture_guard = crate::test_support::STDERR_CAPTURE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stderr = gag::BufferRedirect::stderr().expect("stderr capture must install");
        let args = json!({"extension": EXTENSION});

        let activated = call_extension_reload(
            &coordinator(
                Box::new(|| Ok(Box::new(candidate(None, None)))),
                EventMode::Commit,
                Some(configured_bounds()),
            ),
            args.clone(),
            &NeverCancelled,
        )
        .unwrap();
        assert_eq!(
            activated,
            json!({
                "outcome": "activated",
                "extension": EXTENSION,
                "active_build": "0b".repeat(32),
                "previous_build": "0a".repeat(32),
                "active_generation": "2",
                "previous_generation": "1",
                "reason": null,
                "restart_required": false
            })
        );

        let aborted = call_extension_reload(
            &coordinator(
                Box::new(|| Err(ReloadReason::CandidateInitializeFailed)),
                EventMode::BeginError(ReloadReason::EventBufferOverflow),
                Some(configured_bounds()),
            ),
            args.clone(),
            &NeverCancelled,
        )
        .unwrap();
        assert_eq!(aborted["outcome"], "aborted");
        assert_eq!(aborted["reason"]["code"], "event_buffer_overflow");

        let not_configured = call_extension_reload(
            &coordinator(
                Box::new(|| Err(ReloadReason::CandidateInitializeFailed)),
                EventMode::Commit,
                None,
            ),
            args.clone(),
            &NeverCancelled,
        )
        .unwrap();
        assert_eq!(not_configured["outcome"], "reload_not_configured");
        assert_eq!(not_configured["active_build"], "0a".repeat(32));

        let reason_cases = [
            (ReloadReason::UnknownExtension, "unknown_extension", None),
            (ReloadReason::Disabled, "disabled", None),
            (ReloadReason::Quarantined, "quarantined", None),
            (ReloadReason::Unsupported, "unsupported", None),
            (ReloadReason::NotRunning, "not_running", None),
            (ReloadReason::StateOwned, "state_owned", None),
            (ReloadReason::ConcurrentReload, "concurrent_reload", None),
            (ReloadReason::CandidateCrashed, "candidate_crashed", None),
            (
                ReloadReason::CandidateInitializeFailed,
                "candidate_initialize_failed",
                None,
            ),
            (
                ReloadReason::CandidateInitializeTimedOut,
                "candidate_initialize_timed_out",
                None,
            ),
            (ReloadReason::CandidateExited, "candidate_exited", None),
            (
                ReloadReason::ContractMismatch(ContractField::Identity),
                "contract_mismatch",
                Some("identity"),
            ),
            (
                ReloadReason::ContractMismatch(ContractField::ProtocolVersion),
                "contract_mismatch",
                Some("protocol_version"),
            ),
            (
                ReloadReason::ContractMismatch(ContractField::ReloadPolicy),
                "contract_mismatch",
                Some("reload_policy"),
            ),
            (
                ReloadReason::ContractMismatch(ContractField::Permissions),
                "contract_mismatch",
                Some("permissions"),
            ),
            (
                ReloadReason::ContractMismatch(ContractField::Capabilities),
                "contract_mismatch",
                Some("capabilities"),
            ),
            (
                ReloadReason::ContractMismatch(ContractField::Events),
                "contract_mismatch",
                Some("events"),
            ),
            (
                ReloadReason::ContractMismatch(ContractField::ToolSet),
                "contract_mismatch",
                Some("tool_set"),
            ),
            (
                ReloadReason::ContractMismatch(ContractField::ToolDescription),
                "contract_mismatch",
                Some("tool_description"),
            ),
            (
                ReloadReason::ContractMismatch(ContractField::ToolSchema),
                "contract_mismatch",
                Some("tool_schema"),
            ),
            (ReloadReason::MutationDenied, "mutation_denied", None),
            (
                ReloadReason::EventBufferOverflow,
                "event_buffer_overflow",
                None,
            ),
            (
                ReloadReason::DrainDeadlineExceeded,
                "drain_deadline_exceeded",
                None,
            ),
            (
                ReloadReason::ActiveGenerationChanged,
                "active_generation_changed",
                None,
            ),
            (ReloadReason::DaemonStopping, "daemon_stopping", None),
            (ReloadReason::CleanupFailed, "cleanup_failed", None),
        ];
        for (reason, code, field) in reason_cases {
            let response =
                call_extension_reload(&error_coordinator(reason), args.clone(), &NeverCancelled)
                    .unwrap();
            assert_eq!(response["outcome"], "rejected", "reason {code}");
            assert_eq!(response["reason"]["code"], code, "reason {code}");
            let expected_field = field.map_or(Value::Null, |field| Value::String(field.to_owned()));
            assert_eq!(response["reason"]["field"], expected_field, "reason {code}");
            assert_eq!(
                response["restart_required"],
                code == "contract_mismatch",
                "reason {code}"
            );
            assert_private_values_absent(&response.to_string());
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let unknown = Arc::new(ReloadCoordinator::new(
            Arc::new(TestTargets {
                spec: TargetSpec::Unknown,
                calls,
                _registry: None,
            }),
            Arc::new(TestCandidates {
                factory: Mutex::new(Some(Box::new(|| {
                    Err(ReloadReason::CandidateInitializeFailed)
                }))),
            }),
            Arc::new(TestEvents(EventMode::Commit)),
            Arc::new(FixedClock(Instant::now())),
            Some(configured_bounds()),
        ));
        let no_active = call_extension_reload(&unknown, args.clone(), &NeverCancelled).unwrap();
        assert_eq!(no_active["active_build"], Value::Null);
        assert_eq!(no_active["active_generation"], Value::Null);

        let (overflow_targets, _) = target(ReloadPolicy::Stateless, false);
        let mut overflow_bounds = configured_bounds();
        overflow_bounds.operation = Duration::MAX;
        let internal = Arc::new(ReloadCoordinator::new(
            overflow_targets,
            Arc::new(TestCandidates {
                factory: Mutex::new(Some(Box::new(|| {
                    Err(ReloadReason::CandidateInitializeFailed)
                }))),
            }),
            Arc::new(TestEvents(EventMode::Commit)),
            Arc::new(FixedClock(Instant::now())),
            Some(overflow_bounds),
        ));
        let error = call_extension_reload(&internal, args.clone(), &NeverCancelled).unwrap_err();
        assert!(matches!(
            error,
            ToolError::ExecutionFailed(message)
                if message == "extension reload failed during inspect"
        ));

        let commit_error = call_extension_reload(
            &coordinator(
                Box::new(|| Ok(Box::new(candidate(None, None)))),
                EventMode::ReturnWithoutCommit,
                Some(configured_bounds()),
            ),
            args,
            &NeverCancelled,
        )
        .unwrap_err();
        assert!(matches!(
            commit_error,
            ToolError::ExecutionFailed(message)
                if message == "extension reload failed during commit"
        ));

        for (phase, phase_name) in [
            (ReloadPhase::Inspect, "inspect"),
            (ReloadPhase::Fence, "fence"),
            (ReloadPhase::Prepare, "prepare"),
            (ReloadPhase::Validate, "validate"),
            (ReloadPhase::Drain, "drain"),
            (ReloadPhase::Commit, "commit"),
            (ReloadPhase::Cleanup, "cleanup"),
        ] {
            let error = map_reload_error(ReloadError::Internal { phase });
            assert!(matches!(
                error,
                ToolError::ExecutionFailed(message)
                    if message == format!("extension reload failed during {phase_name}")
            ));
        }

        let mut logs = String::new();
        stderr
            .read_to_string(&mut logs)
            .expect("captured logs must be readable");
        assert_private_values_absent(&logs);
    }

    #[test]
    fn extension_reload_rejects_invalid_arguments_before_coordinator() {
        let _capture_guard = crate::test_support::STDERR_CAPTURE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stderr = gag::BufferRedirect::stderr().expect("stderr capture must install");
        let calls = Arc::new(AtomicUsize::new(0));
        let coordinator = Arc::new(ReloadCoordinator::new(
            Arc::new(TestTargets {
                spec: TargetSpec::Unknown,
                calls: Arc::clone(&calls),
                _registry: None,
            }),
            Arc::new(TestCandidates {
                factory: Mutex::new(Some(Box::new(|| {
                    Err(ReloadReason::CandidateInitializeFailed)
                }))),
            }),
            Arc::new(TestEvents(EventMode::Commit)),
            Arc::new(FixedClock(Instant::now())),
            Some(configured_bounds()),
        ));
        let cases = [
            json!({}),
            json!({"extension": 7}),
            json!({"extension": ""}),
            json!({"extension": EXTENSION, SECRET_REQUEST: SECRET_CONTENT}),
        ];

        for args in cases {
            let error = call_extension_reload(&coordinator, args, &NeverCancelled).unwrap_err();
            assert!(matches!(error, ToolError::InvalidArgs(_)));
            assert_private_values_absent(&error.to_string());
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let mut logs = String::new();
        stderr
            .read_to_string(&mut logs)
            .expect("captured logs must be readable");
        assert_private_values_absent(&logs);
    }

    #[test]
    fn extension_reload_cancellation_waits_for_cleanup() {
        let cancellation = Arc::new(TestCancellation::default());
        let (prepared_tx, prepared_rx) = mpsc::channel();
        let (prepare_release_tx, prepare_release_rx) = mpsc::channel();
        let (cleanup_started_tx, cleanup_started_rx) = mpsc::channel();
        let (cleanup_release_tx, cleanup_release_rx) = mpsc::channel();
        let coordinator = coordinator(
            Box::new(move || {
                prepared_tx.send(()).unwrap();
                prepare_release_rx.recv().unwrap();
                Ok(Box::new(candidate(
                    Some(cleanup_started_tx),
                    Some(cleanup_release_rx),
                )))
            }),
            EventMode::Commit,
            Some(configured_bounds()),
        );
        let (result_tx, result_rx) = mpsc::channel();
        let worker_cancellation = Arc::clone(&cancellation);
        let worker = thread::spawn(move || {
            let result = call_extension_reload(
                &coordinator,
                json!({"extension": EXTENSION}),
                worker_cancellation.as_ref(),
            );
            result_tx.send(result).unwrap();
        });

        prepared_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("candidate preparation must begin");
        cancellation.cancel();
        prepare_release_tx.send(()).unwrap();
        cleanup_started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("cancellation must synchronously enter candidate cleanup");
        assert!(
            matches!(result_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "the handler returned cancellation before cleanup completed"
        );
        cleanup_release_tx.send(()).unwrap();
        let result = result_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("handler must return after cleanup completes");
        assert!(matches!(result, Err(ToolError::Cancelled)));
        worker.join().unwrap();
    }
}
