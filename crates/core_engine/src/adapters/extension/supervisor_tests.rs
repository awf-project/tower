//! Spec 24 — supervision & fault model integration tests.
//!
//! Uses the real fault-fixture binaries built by the workspace:
//!   - `fixture_hang_forever`   — reads initialize then sleeps forever (AC1)
//!   - `fixture_crash_on_init`  — reads initialize then exits(1) (AC2)
//!   - `fixture_exit_nonzero`   — completes init, exits(42) on invokeTool (AC2 variant)
//!   - `fixture_garbage_frames` — completes init, emits garbage on invokeTool (AC3)
//!
//! All tests use in-memory port doubles (no real disk/DB).
//! Tests assert both the returned fault AND that the host process is still running
//! (i.e. the test thread itself continues normally — AC5/U2).

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use extension_protocol::manifest::{Activation, CapabilitiesSection, EventsSection};
use extension_protocol::{Capability, ExtensionFault, ExtensionManifest, ToolDecl};
use serde_json::json;

use super::discovery::{
    ExtensionInitConfigMap, PinnedExecutable, ReloadSourceError, load_extensions_with_register,
};
use super::host_deps::{FsAdapter, HostDeps, UnsupportedApplyEditsHost};
use super::sidecar::{SidecarHostAdapter, install_sidecar_lifecycle_probe};
use super::supervisor::{
    CandidatePreparationError, ExtensionSupervisor, ReloadCandidatePreparer, ReloadSourceProvider,
    SidecarPreparedReloadCandidate, SidecarReloadCandidateAdapter,
};
use crate::adapters::formatter::NoOpFormatQueue;
use crate::adapters::{InMemoryAstIndex, InMemoryFs};
use crate::application::extension_reload::{
    PreparedReloadCandidate, ReloadActivation, ReloadBounds, ReloadClock, ReloadCoordinator,
    ReloadEventPort, ReloadFenceToken, ReloadReason, ReloadRequest, ReloadStatus, ReloadTarget,
    ReloadTargetPort, ReloadTargetState,
};
use crate::domain::extension_host::{
    ExtensionApplicationError, ExtensionBuildId, ExtensionCallError, ExtensionGeneration,
    ExtensionId, ExtensionProcessGeneration, ExtensionRegistry,
};
use crate::domain::{CancellationSignal, ExtensionInstance};
use crate::ports::ExtensionHostPort;

// ── Binary-path helpers ───────────────────────────────────────────────────────

fn workspace_root() -> std::path::PathBuf {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    std::path::Path::new(manifest_dir)
        .parent() // crates/
        .unwrap()
        .parent() // tower/
        .unwrap()
        .to_owned()
}

fn fixture_bin(name: &str) -> String {
    workspace_root()
        .join("target")
        .join("debug")
        .join(name)
        .to_str()
        .unwrap()
        .to_owned()
}

// ── HostDeps builder ──────────────────────────────────────────────────────────

fn make_deps() -> HostDeps {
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

fn make_manifest(bin: &str) -> ExtensionManifest {
    ExtensionManifest {
        name: "fixture".to_owned(),
        version: "0.1.0".to_owned(),
        command: vec![bin.to_owned()],
        activation: Activation::Eager,
        tools: vec![],
        events: EventsSection::default(),
        capabilities: CapabilitiesSection::default(),
        reload: extension_protocol::ReloadPolicy::Unsupported,
    }
}

fn application_then_success_manifest() -> ExtensionManifest {
    let script = r#"
read -r initialize
printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{"type":"Initialized","data":{"tools":[],"events":[],"capabilities":[]}}}'
read -r first_invoke
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"type":"Error","data":{"code":-32000,"message":"request rejected"}}}'
read -r second_invoke
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"type":"ToolResult","data":{"same_process":true}}}'
read -r shutdown
printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"type":"Ack"}}'
"#;
    ExtensionManifest {
        name: "structured_error_fixture".to_owned(),
        version: "0.1.0".to_owned(),
        command: vec!["sh".to_owned(), "-c".to_owned(), script.to_owned()],
        activation: Activation::Eager,
        tools: vec![],
        events: EventsSection::default(),
        capabilities: CapabilitiesSection::default(),
        reload: extension_protocol::ReloadPolicy::Unsupported,
    }
}

fn request_gate_manifest(marker: &std::path::Path, release: &std::path::Path) -> ExtensionManifest {
    let script = r#"
read -r initialize
printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{"type":"Initialized","data":{"tools":[],"events":[],"capabilities":[]}}}'
read -r invoke
: > "$1"
while [ ! -e "$2" ]; do sleep 0.01; done
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"type":"ToolResult","data":{"released":true}}}'
read -r shutdown
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"type":"Ack"}}'
"#;
    ExtensionManifest {
        name: "request_gate".to_owned(),
        version: "0.1.0".to_owned(),
        command: vec![
            "sh".to_owned(),
            "-c".to_owned(),
            script.to_owned(),
            "request-gate".to_owned(),
            marker.display().to_string(),
            release.display().to_string(),
        ],
        activation: Activation::Eager,
        tools: vec![ToolDecl {
            name: "run".to_owned(),
            description: "release-gated request".to_owned(),
            schema_json: "{}".to_owned(),
        }],
        events: EventsSection::default(),
        capabilities: CapabilitiesSection::default(),
        reload: extension_protocol::ReloadPolicy::Unsupported,
    }
}

fn wait_for_file(path: &std::path::Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "fixture did not reach the request gate"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// AC1 — Timeout: hang-forever fixture killed within REQUEST_TIMEOUT
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn unlimited_sidecar_request_completes_after_fixture_release() {
    let workspace = tempfile::tempdir().expect("create fixture directory");
    let marker = workspace.path().join("request-started");
    let release = workspace.path().join("release");
    let manifest = request_gate_manifest(&marker, &release);
    let mut adapter = SidecarHostAdapter::spawn(manifest, make_deps(), None, None)
        .expect("an unlimited sidecar must initialize");
    let (tx, rx) = std::sync::mpsc::channel();

    let request = std::thread::spawn(move || {
        let result = adapter.call_tool("run", json!({}), &crate::domain::NeverCancelled);
        tx.send(result).expect("return request result");
        adapter.shutdown();
    });

    wait_for_file(&marker);
    assert!(
        rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "an absent budget must keep the request pending until the fixture releases it"
    );
    std::fs::write(&release, "release").expect("release fixture request");
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2))
            .expect("released request completes")
            .expect("released request succeeds"),
        json!({"released": true})
    );
    request.join().expect("request thread joins");
}

#[test]
fn configured_sidecar_timeout_reports_operation_layer_and_budget() {
    let workspace = tempfile::tempdir().expect("create fixture directory");
    let marker = workspace.path().join("request-started");
    let release = workspace.path().join("never-release");
    let manifest = request_gate_manifest(&marker, &release);
    let mut adapter = SidecarHostAdapter::spawn(
        manifest,
        make_deps(),
        Some(Duration::from_millis(125)),
        None,
    )
    .expect("fixture initializes within the configured budget");

    let error = adapter
        .call_tool("run", json!({}), &crate::domain::NeverCancelled)
        .expect_err("the release-gated request must expire");
    assert_eq!(
        error,
        ExtensionCallError::Fault(ExtensionFault::Timeout {
            detail: extension_protocol::TimeoutDetail {
                operation: "invokeTool".to_owned(),
                layer: "host".to_owned(),
                budget_ms: 125,
            },
        })
    );
}

#[test]
fn configured_sidecar_timeout_does_not_quarantine_a_healthy_restart() {
    // The one budget covers both initialize and the call. Only the call
    // hangs, so the budget must leave room for the restarted `sh` to spawn
    // and initialize on a loaded machine; 125ms did not.
    let budget = Duration::from_secs(2);
    let workspace = tempfile::tempdir().expect("create fixture directory");
    let attempts = workspace.path().join("attempts");
    let script = r#"
attempt=0
if [ -e "$1" ]; then attempt=$(cat "$1"); fi
attempt=$((attempt + 1))
printf '%s' "$attempt" > "$1"
read -r initialize
printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{"type":"Initialized","data":{"tools":[],"events":[],"capabilities":[]}}}'
read -r invoke
if [ "$attempt" -eq 1 ]; then
  while :; do sleep 1; done
fi
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"type":"ToolResult","data":{"restarted":true}}}'
read -r shutdown
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"type":"Ack"}}'
"#;
    let mut manifest = make_manifest("sh");
    manifest.command = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        script.to_owned(),
        "timeout-then-recover".to_owned(),
        attempts.display().to_string(),
    ];
    manifest.tools.push(ToolDecl {
        name: "run".to_owned(),
        description: "timeout then recover".to_owned(),
        schema_json: "{}".to_owned(),
    });
    let supervisor = ExtensionSupervisor::new(manifest, make_deps(), Some(budget), None);
    let mut registry = crate::domain::extension_host::ExtensionRegistry::new();
    registry
        .register(Box::new(supervisor))
        .expect("register supervised sidecar");

    match registry.invoke("run", json!({}), &crate::domain::NeverCancelled) {
        Err(crate::domain::extension_host::InvokeError::Fault(ExtensionFault::Timeout {
            detail,
        })) => assert_eq!(
            detail.operation, "invokeTool",
            "the first attempt must time out on the hanging call, not on initialize"
        ),
        other => panic!("expected the hanging call to time out, got {other:?}"),
    }
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(
        registry
            .invoke("run", json!({}), &crate::domain::NeverCancelled)
            .expect("the same registry routes to the healthy restart"),
        json!({"restarted": true})
    );
}

/// AC1: Given a `hang-forever` fixture, When spawned (initialize hangs),
/// Then `spawn` returns `Timeout` within the deadline; the calling thread survives.
#[test]
fn ac1_initialize_timeout_returns_fault_host_survives() {
    let bin = fixture_bin("fixture_hang_forever");
    let manifest = make_manifest(&bin);
    // Use a very short timeout so the test completes quickly.
    let short = Duration::from_millis(300);

    let result = SidecarHostAdapter::spawn(manifest, make_deps(), short, None);

    // spawn returns Result<Box<dyn ExtensionInstance>, ExtensionFault>.
    // Box<dyn ExtensionInstance> lacks Debug, so extract the error.
    assert!(result.is_err(), "hang-forever must return a fault");
    let fault = result.err().expect("just checked is_err()");
    assert!(
        matches!(fault, ExtensionFault::Timeout { .. }),
        "must be Timeout, got: {fault:?}"
    );
    // The test thread is still alive — host survived (U2 / AC5).
}

/// AC1 variant: supervisor wrapping hang-forever returns Timeout from call_tool.
/// (The supervisor tries to spawn the child on first call; spawn hangs → Timeout.)
#[test]
fn ac1_supervisor_timeout_returns_fault() {
    let bin = fixture_bin("fixture_hang_forever");
    let manifest = make_manifest(&bin);
    let short = Duration::from_millis(300);

    let mut sup = ExtensionSupervisor::new(manifest, make_deps(), short, None);

    // call_tool returns Result<Value, ExtensionCallError>; Value: Debug.
    let result = sup.call_tool("run", json!({}), &crate::domain::NeverCancelled);
    let fault = result.expect_err("hang-forever call_tool must fault");
    assert!(
        matches!(
            fault,
            ExtensionCallError::Fault(ExtensionFault::Timeout { .. })
        ),
        "supervisor must surface Timeout, got: {fault:?}"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// AC2 — Crash: crash-on-init fixture → Crashed fault + later call respawns
// ═══════════════════════════════════════════════════════════════════════════

/// AC2a: Given `crash-on-init`, When `spawn` is called, Then it returns
/// `ExtensionFault::Crashed` (exit during initialize handshake).
#[test]
fn sidecar_initialization_exit_returns_crash() {
    let bin = fixture_bin("fixture_crash_on_init");
    let manifest = make_manifest(&bin);

    let result = SidecarHostAdapter::spawn(manifest, make_deps(), Duration::from_secs(5), None);

    assert!(result.is_err(), "crash-on-init must fault");
    let fault = result.err().expect("just checked is_err()");
    assert!(
        matches!(fault, ExtensionFault::Crashed { .. }),
        "must be Crashed, got: {fault:?}"
    );
}

/// AC2b: Given `exit-nonzero` (crashes after init during invokeTool), When
/// `call_tool` is called, Then it returns `ExtensionFault::Crashed`.
#[test]
fn sidecar_nonzero_tool_exit_returns_crash() {
    let bin = fixture_bin("fixture_exit_nonzero");
    let manifest = make_manifest(&bin);

    let mut instance =
        SidecarHostAdapter::spawn(manifest, make_deps(), Duration::from_secs(5), None)
            .unwrap_or_else(|e| panic!("exit_nonzero must initialize successfully, got: {e:?}"));

    // The fixture exits(42) when it receives invokeTool.
    // call_tool returns Result<Value, ExtensionCallError>; Value: Debug.
    let result = instance.call_tool("run", json!({}), &crate::domain::NeverCancelled);
    let fault = result.expect_err("exit-nonzero call_tool must fault");
    assert!(
        matches!(
            fault,
            ExtensionCallError::Fault(ExtensionFault::Crashed { .. })
        ),
        "must be Crashed, got: {fault:?}"
    );
}

/// AC2c: Given `ExtensionSupervisor` wrapping `exit-nonzero`, When called once
/// (Crashed), Then a second call is attempted after backoff and also returns a
/// fault (the fixture always crashes). The supervisor enters Backoff and does NOT
/// block the caller.
#[test]
fn supervisor_returns_crash_during_restart_backoff() {
    let bin = fixture_bin("fixture_exit_nonzero");
    let manifest = make_manifest(&bin);
    let timeout = Duration::from_secs(5);

    let mut sup = ExtensionSupervisor::new(manifest, make_deps(), timeout, None);

    // First call: spawn succeeds, call_tool crashes → Crashed.
    let fault1 = sup
        .call_tool("run", json!({}), &crate::domain::NeverCancelled)
        .expect_err("first call must fault");
    assert!(
        matches!(
            fault1,
            ExtensionCallError::Fault(ExtensionFault::Crashed { .. })
        ),
        "first call must be Crashed, got: {fault1:?}"
    );

    // Second call immediately: backoff not elapsed → still Crashed but host alive.
    let fault2 = sup
        .call_tool("run", json!({}), &crate::domain::NeverCancelled)
        .expect_err("second call must fault (in backoff)");
    assert!(
        matches!(
            fault2,
            ExtensionCallError::Fault(ExtensionFault::Crashed { .. })
        ),
        "second call must be Crashed, got: {fault2:?}"
    );
    // Test thread alive — host survived.
}

// ═══════════════════════════════════════════════════════════════════════════
// AC3 — ProtocolError: garbage-frames fixture → ProtocolError
// ═══════════════════════════════════════════════════════════════════════════

/// AC3: Given `garbage-frames`, When `call_tool` is called, Then the host
/// returns `ProtocolError`; no panic.
#[test]
fn malformed_sidecar_frames_return_protocol_error_or_crash() {
    let bin = fixture_bin("fixture_garbage_frames");
    let manifest = make_manifest(&bin);

    let mut instance =
        SidecarHostAdapter::spawn(manifest, make_deps(), Duration::from_secs(5), None)
            .unwrap_or_else(|e| panic!("garbage_frames must initialize successfully, got: {e:?}"));

    // call_tool returns Result<Value, ExtensionFault>; Value: Debug.
    let result = instance.call_tool("run", json!({}), &crate::domain::NeverCancelled);
    let fault = result.expect_err("garbage-frames call_tool must fault");
    assert!(
        matches!(
            fault,
            ExtensionCallError::Fault(
                ExtensionFault::ProtocolError { .. } | ExtensionFault::Crashed { .. }
            )
        ),
        "must be ProtocolError or Crashed (EOF follows garbage), got: {fault:?}"
    );
    // No panic — host survived (U2).
}

/// AC3 via supervisor: garbage-frames through supervisor reports a fault that
/// the registry can count.
#[test]
fn ac3_supervisor_garbage_frames_reports_fault() {
    let bin = fixture_bin("fixture_garbage_frames");
    let manifest = make_manifest(&bin);

    let mut sup = ExtensionSupervisor::new(manifest, make_deps(), Duration::from_secs(5), None);

    let result = sup.call_tool("run", json!({}), &crate::domain::NeverCancelled);

    assert!(
        result.is_err(),
        "garbage-frames must return a fault through supervisor"
    );
    let fault = result.unwrap_err();
    assert!(
        !matches!(
            fault,
            ExtensionCallError::Fault(ExtensionFault::Quarantined)
        ),
        "supervisor never generates Quarantined — that is the registry's job"
    );
}

#[test]
fn f008_application_supervisor_passes_through_without_restart_and_allows_absent_data() {
    let manifest = application_then_success_manifest();
    let mut supervisor =
        ExtensionSupervisor::new(manifest, make_deps(), Duration::from_secs(5), None);

    let error = supervisor
        .call_tool("rename", json!({}), &crate::domain::NeverCancelled)
        .expect_err("the fixture's first call must be rejected");
    assert_eq!(
        error,
        ExtensionCallError::Application(ExtensionApplicationError {
            code: -32_000,
            message: "request rejected".to_owned(),
            data: None,
        })
    );

    let result = supervisor
        .call_tool("rename", json!({}), &crate::domain::NeverCancelled)
        .expect("an application error must leave the live sidecar available");
    assert_eq!(result, json!({"same_process": true}));
    supervisor.shutdown();
}

#[test]
fn f008_application_true_fault_control_enters_supervision_backoff() {
    let manifest = make_manifest(&fixture_bin("fixture_exit_nonzero"));
    let mut supervisor =
        ExtensionSupervisor::new(manifest, make_deps(), Duration::from_secs(5), None);

    let first = supervisor
        .call_tool("run", json!({}), &crate::domain::NeverCancelled)
        .expect_err("process exit must be a genuine fault");
    assert!(matches!(
        first,
        ExtensionCallError::Fault(ExtensionFault::Crashed { .. })
    ));

    let second = supervisor
        .call_tool("run", json!({}), &crate::domain::NeverCancelled)
        .expect_err("the immediate retry must observe supervision backoff");
    assert!(matches!(
        second,
        ExtensionCallError::Fault(ExtensionFault::Crashed { .. })
    ));

    let timeout_manifest = make_manifest(&fixture_bin("fixture_hang_forever"));
    let mut timeout_supervisor = ExtensionSupervisor::new(
        timeout_manifest,
        make_deps(),
        Duration::from_millis(300),
        None,
    );
    assert_eq!(
        timeout_supervisor
            .call_tool("run", json!({}), &crate::domain::NeverCancelled)
            .expect_err("a supervision deadline must remain a genuine fault"),
        ExtensionCallError::Fault(ExtensionFault::Timeout {
            detail: extension_protocol::TimeoutDetail {
                operation: "initialize".into(),
                layer: "host".into(),
                budget_ms: 300,
            },
        })
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// AC4 — No Quarantined from supervisor (quarantine policy is the registry's)
// ═══════════════════════════════════════════════════════════════════════════

/// AC4: Multiple consecutive faults from the supervisor are all Crashed/Timeout
/// (never Quarantined — the supervisor does not decide that).
/// This confirms the registry can count them toward the quarantine threshold.
#[test]
fn ac4_supervisor_never_generates_quarantined_fault() {
    let bin = fixture_bin("fixture_crash_on_init");
    let manifest = make_manifest(&bin);
    let timeout = Duration::from_secs(2);

    let mut sup = ExtensionSupervisor::new(manifest, make_deps(), timeout, None);

    for i in 0..5u32 {
        // Wait past any backoff before each retry.
        // BASE_BACKOFF is 100ms; 200ms padding is sufficient for first few attempts.
        let wait_ms = 200u64.saturating_mul(1u64.checked_shl(i.min(4)).unwrap_or(u64::MAX));
        std::thread::sleep(Duration::from_millis(wait_ms));

        let result = sup.call_tool("run", json!({}), &crate::domain::NeverCancelled);
        match result {
            Err(ExtensionCallError::Fault(ExtensionFault::Quarantined)) => {
                panic!("supervisor must never emit Quarantined — that is the registry (call {i})");
            }
            Err(_) | Ok(_) => {
                // Any non-Quarantined outcome is acceptable here.
            }
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// AC5 / U2 — Host + MCP link survival
// ═══════════════════════════════════════════════════════════════════════════

/// AC5 / U2: While a misbehaving extension is being handled, a cooperative
/// extension continues to respond normally.
///
/// Sequence:
///   1. Spawn `fixture_crash_on_init` → faults immediately.
///   2. Spawn `test_helper_extension` → succeeds and echoes params.
#[test]
fn ac5_misbehaving_ext_does_not_affect_cooperative_ext() {
    let crash_bin = fixture_bin("fixture_crash_on_init");
    let crash_manifest = make_manifest(&crash_bin);

    // Spawn the bad extension — expect it to fault.
    let crash_result =
        SidecarHostAdapter::spawn(crash_manifest, make_deps(), Duration::from_secs(3), None);
    assert!(
        crash_result.is_err(),
        "crash-on-init must fault at spawn time"
    );

    // Now spawn the cooperative test_helper and verify it still works.
    let helper_bin = workspace_root()
        .join("target")
        .join("debug")
        .join("test_helper_extension")
        .to_str()
        .unwrap()
        .to_owned();
    let helper_manifest = ExtensionManifest {
        name: "helper".to_owned(),
        version: "0.1.0".to_owned(),
        command: vec![helper_bin],
        activation: Activation::Eager,
        tools: vec![],
        events: EventsSection::default(),
        capabilities: CapabilitiesSection::default(),
        reload: extension_protocol::ReloadPolicy::Unsupported,
    };

    let mut helper =
        SidecarHostAdapter::spawn(helper_manifest, make_deps(), Duration::from_secs(10), None)
            .unwrap_or_else(|e| {
                panic!("test_helper must still spawn after crash-on-init fault; got: {e:?}")
            });

    let result = helper.call_tool(
        "echo",
        json!({"ping": "pong"}),
        &crate::domain::NeverCancelled,
    );
    assert!(
        result.is_ok(),
        "test_helper must respond after crash-on-init fault; got: {result:?}"
    );
    assert_eq!(result.unwrap(), json!({"ping": "pong"}));

    helper.shutdown();
}

// ═══════════════════════════════════════════════════════════════════════════
// Backoff unit test (pure computation, no real processes)
// ═══════════════════════════════════════════════════════════════════════════

/// The backoff formula grows exponentially and is capped at 30 s.
/// This mirrors the implementation in `supervisor::backoff_for_attempt`.
#[test]
fn backoff_formula_grows_and_caps() {
    // Local copy of the formula for verification (same logic as supervisor.rs).
    fn backoff(n: u32) -> Duration {
        let factor: u128 = 1u128.checked_shl(n).unwrap_or(u128::MAX);
        let ms = (100u128).saturating_mul(factor).min(30_000);
        Duration::from_millis(ms as u64)
    }

    assert_eq!(backoff(0), Duration::from_millis(100));
    assert_eq!(backoff(1), Duration::from_millis(200));
    assert_eq!(backoff(4), Duration::from_millis(1_600));
    // 2^8 * 100 = 25_600 ms
    assert_eq!(backoff(8), Duration::from_millis(25_600));
    // 2^9 * 100 = 51_200 ms → capped at 30_000 ms
    assert_eq!(backoff(9), Duration::from_millis(30_000));
    assert_eq!(backoff(100), Duration::from_millis(30_000));
}

// ═══════════════════════════════════════════════════════════════════════════
// Regression — shutdown must not deadlock joining the reader thread before the
// child is killed. An extension that completes `initialize` but then ignores the
// cooperative `shutdown` request must still be reaped via SIGTERM/SIGKILL, so
// `shutdown()` returns within its kill-escalation budget instead of blocking
// forever on the reader thread (which never sees stdout EOF while the child is
// alive). See `fixture_ignore_shutdown`.
// ═══════════════════════════════════════════════════════════════════════════

/// REG: Given an extension that never honours `shutdown`, When the host shuts it
/// down, Then `shutdown()` returns promptly via kill escalation rather than
/// deadlocking by joining the reader thread before killing the child.
#[test]
fn shutdown_reaps_extension_that_ignores_shutdown_request() {
    let bin = fixture_bin("fixture_ignore_shutdown");
    let manifest = make_manifest(&bin);
    let deps = make_deps();

    let mut adapter = SidecarHostAdapter::spawn(manifest, deps, Duration::from_secs(15), None)
        .expect("ignore_shutdown fixture must complete initialize and spawn");

    let start = std::time::Instant::now();
    adapter
        .shutdown_until(Instant::now() - Duration::from_millis(1))
        .expect("an exhausted deadline must still kill, reap, and join");
    let elapsed = start.elapsed();

    // An exhausted absolute deadline must not start a fresh graceful-shutdown
    // budget. The buggy default trait path waits through the ordinary shutdown
    // escalation, while the adapter override kills and reaps immediately.
    assert!(
        elapsed < Duration::from_secs(1),
        "shutdown_until() must honor an exhausted deadline while reaping, but took {elapsed:?}",
    );
}

#[test]
fn shutdown_deadline_bounds_reader_blocked_in_host_call() {
    let workspace = tempfile::tempdir().expect("create blocked host-call fixture");
    let release = workspace.path().join("release");
    let entered = workspace.path().join("entered");
    let script = r#"
read -r initialize
printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{"type":"Initialized","data":{"tools":[],"events":[],"capabilities":["list_files"]}}}'
while [ ! -e "$1" ]; do sleep 0.01; done
: > "$2"
printf '%s\n' '{"jsonrpc":"2.0","id":91,"method":"workspace/listFiles","params":{}}'
read -r response
"#;
    let manifest = ExtensionManifest {
        name: "blocked-reader".to_owned(),
        version: "0.1.0".to_owned(),
        command: vec![
            "sh".to_owned(),
            "-c".to_owned(),
            script.to_owned(),
            "blocked-reader".to_owned(),
            release.display().to_string(),
            entered.display().to_string(),
        ],
        activation: Activation::Eager,
        tools: vec![],
        events: EventsSection::default(),
        capabilities: CapabilitiesSection {
            required: vec!["list_files".to_owned()],
        },
        reload: extension_protocol::ReloadPolicy::Unsupported,
    };
    let fs = Arc::new(Mutex::new(InMemoryFs::new()));
    let deps = HostDeps {
        fs: fs.clone(),
        ast_index: Arc::new(InMemoryAstIndex::new()),
        format_queue: Arc::new(NoOpFormatQueue),
        apply_edits: Arc::new(UnsupportedApplyEditsHost),
        push_tx: None,
        agent_memory_storage: None,
        agent_memory_namespace: None,
    };
    let mut adapter = SidecarHostAdapter::spawn(manifest, deps, None::<Duration>, None)
        .expect("blocked-reader fixture initializes");
    let fs_guard = fs.lock().expect("hold filesystem backend");
    std::fs::write(&release, "release").expect("release fixture host call");
    wait_for_file(&entered);
    std::thread::sleep(Duration::from_millis(20));

    let (result_tx, result_rx) = std::sync::mpsc::channel();
    let shutdown = std::thread::spawn(move || {
        let result = adapter.shutdown_until(Instant::now() + Duration::from_millis(50));
        result_tx.send(result).expect("report bounded shutdown");
    });
    let bounded = result_rx.recv_timeout(Duration::from_millis(250));
    drop(fs_guard);
    shutdown.join().expect("shutdown worker must not panic");

    assert!(
        matches!(bounded, Ok(Err(_))),
        "shutdown must return a typed cleanup failure by its absolute deadline, got {bounded:?}"
    );
}

#[test]
fn shutdown_propagates_reader_join_failure() {
    struct PanickingFs;

    impl FsAdapter for PanickingFs {
        fn read_file(&self, _path: &str) -> Result<Vec<u8>, String> {
            unreachable!("fixture only lists files")
        }

        fn list_files(&self) -> Vec<String> {
            panic!("injected HostCall backend panic")
        }
    }

    let script = r#"
read -r initialize
printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{"type":"Initialized","data":{"tools":[],"events":[],"capabilities":["list_files"]}}}'
printf '%s\n' '{"jsonrpc":"2.0","id":91,"method":"workspace/listFiles","params":{}}'
read -r response
"#;
    let manifest = ExtensionManifest {
        name: "panicking-reader".to_owned(),
        version: "0.1.0".to_owned(),
        command: vec!["sh".to_owned(), "-c".to_owned(), script.to_owned()],
        activation: Activation::Eager,
        tools: vec![],
        events: EventsSection::default(),
        capabilities: CapabilitiesSection {
            required: vec!["list_files".to_owned()],
        },
        reload: extension_protocol::ReloadPolicy::Unsupported,
    };
    let deps = HostDeps {
        fs: Arc::new(PanickingFs),
        ast_index: Arc::new(InMemoryAstIndex::new()),
        format_queue: Arc::new(NoOpFormatQueue),
        apply_edits: Arc::new(UnsupportedApplyEditsHost),
        push_tx: None,
        agent_memory_storage: None,
        agent_memory_namespace: None,
    };
    let mut adapter = SidecarHostAdapter::spawn(manifest, deps, None::<Duration>, None)
        .expect("panicking-reader fixture initializes before its HostCall");
    std::thread::sleep(Duration::from_millis(20));

    assert_eq!(
        adapter.shutdown_until(Instant::now() + Duration::from_secs(1)),
        Err(ExtensionFault::ProtocolError {
            message: "extension reader cleanup failed".to_owned(),
        })
    );
}

#[test]
fn normal_spawn_preserves_raw_initialized_contract_source() {
    let script = r#"
read -r initialize
printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{"type":"Initialized","data":{"tools":[{"name":"initialized_tool","description":"raw init tool","schema_json":"{}"}],"events":[],"capabilities":["index_get","request_format"]}}}'
read -r shutdown
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"type":"Ack"}}'
"#;
    let manifest = ExtensionManifest {
        name: "raw-contract-source".to_owned(),
        version: "0.1.0".to_owned(),
        command: vec!["sh".to_owned(), "-c".to_owned(), script.to_owned()],
        activation: Activation::Eager,
        tools: vec![ToolDecl {
            name: "validated_source_tool".to_owned(),
            description: "source-only declaration".to_owned(),
            schema_json: "{}".to_owned(),
        }],
        events: EventsSection::default(),
        capabilities: CapabilitiesSection {
            required: vec!["index_get".to_owned()],
        },
        reload: extension_protocol::ReloadPolicy::Unsupported,
    };
    let mut instance =
        SidecarHostAdapter::spawn(manifest.clone(), make_deps(), Duration::from_secs(2), None)
            .expect("normal sidecar spawn must initialize");

    let (source_manifest, raw_initialized) = instance
        .initialized_contract_source()
        .expect("normal spawn must retain raw initialization contract source");
    assert_eq!(source_manifest, manifest);
    assert_eq!(raw_initialized.tools[0].name, "initialized_tool");
    assert_eq!(
        raw_initialized.capabilities,
        vec![Capability::IndexGet, Capability::RequestFormat]
    );
    assert_eq!(instance.manifest().tools[0].name, "initialized_tool");
    assert_eq!(
        instance.manifest().capabilities.required,
        vec!["index_get".to_owned()],
        "routing declarations must remain capability-filtered"
    );
    instance.shutdown();
}

fn pin_supervisor_fixture(
    root: &Path,
    name: &str,
    script: &str,
    arguments: Vec<String>,
    executable: bool,
) -> (ExtensionManifest, PinnedExecutable) {
    let extension_dir = root.join(name);
    std::fs::create_dir_all(&extension_dir).expect("create extension directory");
    let sidecar = extension_dir.join("sidecar");
    std::fs::write(&sidecar, script).expect("write sidecar fixture");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if executable { 0o751 } else { 0o640 };
        std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(mode))
            .expect("set sidecar fixture permissions");
    }
    let mut command = vec!["./sidecar".to_owned()];
    command.extend(arguments);
    let manifest = ExtensionManifest {
        name: name.to_owned(),
        version: "0.1.0".to_owned(),
        command,
        activation: Activation::Lazy,
        tools: vec![ToolDecl {
            name: "run".to_owned(),
            description: "reload fixture".to_owned(),
            schema_json: "{}".to_owned(),
        }],
        events: EventsSection::default(),
        capabilities: CapabilitiesSection::default(),
        reload: extension_protocol::ReloadPolicy::Stateless,
    };
    std::fs::write(
        extension_dir.join("extension.toml"),
        toml::to_string(&manifest).expect("serialize extension manifest"),
    )
    .expect("write extension manifest");
    let catalog = load_extensions_with_register(
        &[root.to_path_buf()],
        make_deps(),
        None::<Duration>,
        &[],
        &ExtensionInitConfigMap::new(),
        |_, _, _| {},
    );
    catalog
        .reload_source(&ExtensionId::new(name), &root.join("pins"))
        .expect("pin sidecar fixture")
}

struct CancelAfterProcessTreeStarts {
    pid_log: std::path::PathBuf,
}

impl CancellationSignal for CancelAfterProcessTreeStarts {
    fn is_cancelled(&self) -> bool {
        std::fs::read_to_string(&self.pid_log).is_ok_and(|pids| pids.lines().count() >= 2)
    }
}

#[cfg(target_os = "linux")]
fn linux_process_is_running(pid: u32) -> bool {
    std::path::Path::new("/proc").join(pid.to_string()).exists()
}

struct ScriptedReloadSource {
    result: Mutex<Option<Result<(ExtensionManifest, PinnedExecutable), ReloadSourceError>>>,
}

impl ReloadSourceProvider for ScriptedReloadSource {
    fn reload_source(
        &self,
        _extension_id: &ExtensionId,
        _staging_dir: &Path,
    ) -> Result<(ExtensionManifest, PinnedExecutable), ReloadSourceError> {
        self.result
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
            .expect("scripted source is consumed exactly once")
    }
}

struct ScriptedCandidatePreparer {
    error: Mutex<Option<CandidatePreparationError>>,
}

impl ReloadCandidatePreparer for ScriptedCandidatePreparer {
    fn prepare_candidate(
        &self,
        _manifest: ExtensionManifest,
        _pinned: PinnedExecutable,
        _generation: ExtensionProcessGeneration,
        _deadline: Instant,
        _cancellation: &dyn CancellationSignal,
    ) -> Result<SidecarPreparedReloadCandidate, CandidatePreparationError> {
        Err(self
            .error
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
            .expect("scripted preparation error is consumed exactly once"))
    }
}

struct UnreachableCandidatePreparer;

impl ReloadCandidatePreparer for UnreachableCandidatePreparer {
    fn prepare_candidate(
        &self,
        _manifest: ExtensionManifest,
        _pinned: PinnedExecutable,
        _generation: ExtensionProcessGeneration,
        _deadline: Instant,
        _cancellation: &dyn CancellationSignal,
    ) -> Result<SidecarPreparedReloadCandidate, CandidatePreparationError> {
        panic!("source rejection must occur before candidate preparation")
    }
}

struct RealCandidatePreparer {
    deps: HostDeps,
}

impl ReloadCandidatePreparer for RealCandidatePreparer {
    fn prepare_candidate(
        &self,
        manifest: ExtensionManifest,
        pinned: PinnedExecutable,
        generation: ExtensionProcessGeneration,
        deadline: Instant,
        cancellation: &dyn CancellationSignal,
    ) -> Result<SidecarPreparedReloadCandidate, CandidatePreparationError> {
        ExtensionSupervisor::new(manifest.clone(), self.deps.clone(), None::<Duration>, None)
            .prepare_reload_candidate(manifest, pinned, generation, deadline, cancellation)
    }
}

struct MappingTarget {
    target: ReloadTarget,
}

impl ReloadTargetPort for MappingTarget {
    fn inspect(&self, _extension_id: &ExtensionId) -> ReloadTargetState {
        ReloadTargetState::Running(ReloadTarget {
            slot: Arc::clone(&self.target.slot),
            contract: self.target.contract.clone(),
            build_id: self.target.build_id.clone(),
            generation: self.target.generation,
            state_owned: false,
        })
    }
}

struct PrepareOnlyEvents;

impl ReloadEventPort for PrepareOnlyEvents {
    fn begin(
        &self,
        _extension_id: &ExtensionId,
        _generation: ExtensionProcessGeneration,
        _capacity: std::num::NonZeroUsize,
    ) -> Result<ReloadFenceToken, ReloadReason> {
        Ok(ReloadFenceToken::new(1))
    }

    fn catch_up(
        &self,
        _token: ReloadFenceToken,
        _candidate: &dyn PreparedReloadCandidate,
        _deadline: Instant,
        _cancellation: &dyn CancellationSignal,
    ) -> Result<(), ReloadReason> {
        panic!("mapped rejection must occur during preparation")
    }

    fn activate(
        &self,
        _token: ReloadFenceToken,
        _activation: Arc<ReloadActivation>,
        _cancellation: &dyn CancellationSignal,
    ) -> Result<(), ReloadReason> {
        panic!("mapped rejection must not activate")
    }

    fn abort(&self, _token: ReloadFenceToken) {}
}

struct RealReloadClock;

impl ReloadClock for RealReloadClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn remaining(&self, deadline: Instant) -> Duration {
        deadline.saturating_duration_since(Instant::now())
    }
}

fn run_public_reload_rejection(
    adapter: SidecarReloadCandidateAdapter,
) -> crate::application::extension_reload::ReloadResult {
    let mut active_manifest = make_manifest("unused-mapping-active");
    active_manifest.name = "mapped".to_owned();
    active_manifest.reload = extension_protocol::ReloadPolicy::Stateless;
    let initialized = extension_protocol::InitResult {
        tools: Vec::new(),
        events: Vec::new(),
        capabilities: Vec::new(),
    };
    let contract = crate::application::extension_reload::ExtensionContract::from_initialized(
        &active_manifest,
        &initialized,
    )
    .expect("mapping target contract");
    let build_id = ExtensionBuildId::from_digest([4; 32]);
    let generation = ExtensionProcessGeneration::new(1);
    let mut registry = ExtensionRegistry::new();
    registry
        .register_generation(ExtensionGeneration::new(
            Box::new(ExtensionSupervisor::new(
                active_manifest.clone(),
                make_deps(),
                None::<Duration>,
                None,
            )),
            build_id.clone(),
            generation,
        ))
        .expect("register mapping target");
    let slot = registry
        .extension_slot(&ExtensionId::new("mapped"))
        .expect("mapping target slot");
    let coordinator = ReloadCoordinator::new(
        Arc::new(MappingTarget {
            target: ReloadTarget {
                slot,
                contract,
                build_id,
                generation,
                state_owned: false,
            },
        }),
        Arc::new(adapter),
        Arc::new(PrepareOnlyEvents),
        Arc::new(RealReloadClock),
        Some(ReloadBounds {
            operation: Duration::from_secs(2),
            initialize: Duration::from_secs(1),
            drain: Duration::from_secs(1),
            event_buffer_capacity: std::num::NonZeroUsize::new(8).unwrap(),
        }),
    );
    coordinator
        .reload(
            &ReloadRequest {
                extension_id: ExtensionId::new("mapped"),
            },
            &crate::domain::NeverCancelled,
        )
        .expect("mapped business rejection is not an execution error")
}

#[test]
fn rejected_candidate_failures_cleanup_the_process_tree() {
    struct Case {
        name: &'static str,
        script: &'static str,
        cancelled: bool,
    }

    let cases = [
        Case {
            name: "candidate_crash",
            script: "#!/bin/sh\necho $$ > \"$1\"\nsleep 30 </dev/null >/dev/null 2>&1 &\necho $! >> \"$1\"\nexit 17\n",
            cancelled: false,
        },
        Case {
            name: "candidate_hang",
            script: "#!/bin/sh\necho $$ > \"$1\"\nsleep 30 </dev/null >/dev/null 2>&1 &\necho $! >> \"$1\"\nread -r initialize\nwhile :; do sleep 1; done\n",
            cancelled: false,
        },
        Case {
            name: "candidate_init_error",
            script: "#!/bin/sh\necho $$ > \"$1\"\nsleep 30 </dev/null >/dev/null 2>&1 &\necho $! >> \"$1\"\nread -r initialize\nprintf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"type\":\"Error\",\"data\":{\"code\":-32000,\"message\":\"initialize rejected\"}}}'\n",
            cancelled: false,
        },
        Case {
            name: "candidate_exits_after_init",
            script: "#!/bin/sh\necho $$ > \"$1\"\nsleep 30 </dev/null >/dev/null 2>&1 &\necho $! >> \"$1\"\nread -r initialize\nprintf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"type\":\"Initialized\",\"data\":{\"tools\":[],\"events\":[],\"capabilities\":[]}}}'\nexit 0\n",
            cancelled: false,
        },
        Case {
            name: "candidate_cancelled",
            script: "#!/bin/sh\necho $$ > \"$1\"\nsleep 30 </dev/null >/dev/null 2>&1 &\necho $! >> \"$1\"\nread -r initialize\nwhile :; do sleep 1; done\n",
            cancelled: true,
        },
    ];

    for case in cases {
        let workspace = tempfile::tempdir().expect("create case workspace");
        let pid_log = workspace.path().join("pids");
        let (manifest, pinned) = pin_supervisor_fixture(
            workspace.path(),
            case.name,
            case.script,
            vec![pid_log.display().to_string()],
            true,
        );
        let pinned_path = pinned.path().to_owned();
        let lifecycle = install_sidecar_lifecycle_probe(case.name);
        let supervisor =
            ExtensionSupervisor::new(manifest.clone(), make_deps(), None::<Duration>, None);
        let cancel_after_start = CancelAfterProcessTreeStarts {
            pid_log: pid_log.clone(),
        };
        let cancellation: &dyn CancellationSignal = if case.cancelled {
            &cancel_after_start
        } else {
            &crate::domain::NeverCancelled
        };
        let error = supervisor
            .prepare_reload_candidate(
                manifest,
                pinned,
                ExtensionProcessGeneration::new(9),
                Instant::now() + Duration::from_millis(250),
                cancellation,
            )
            .err()
            .unwrap_or_else(|| panic!("{} must reject candidate preparation", case.name));

        match case.name {
            "candidate_crash" => {
                assert!(
                    matches!(
                        error,
                        CandidatePreparationError::Spawn(ExtensionFault::Crashed { .. })
                    ),
                    "{} returned {error:?}",
                    case.name
                )
            }
            "candidate_init_error" => {
                assert!(
                    matches!(error, CandidatePreparationError::Initialize(_)),
                    "{} returned {error:?}",
                    case.name
                )
            }
            "candidate_hang" => {
                assert!(matches!(
                    error,
                    CandidatePreparationError::InitializeTimeout(_)
                ))
            }
            "candidate_exits_after_init" => {
                assert_eq!(error, CandidatePreparationError::Exited)
            }
            "candidate_cancelled" => {}
            _ => unreachable!(),
        }
        assert!(
            !pinned_path.exists(),
            "{} must release its pinned artifact during rejection cleanup",
            case.name
        );
        assert_eq!(lifecycle.cleanup_calls(), 1, "{} cleanup count", case.name);
        assert_eq!(
            lifecycle.reader_exits(),
            1,
            "{} reader exit count",
            case.name
        );
        assert_eq!(
            lifecycle.reader_joins(),
            1,
            "{} reader join count",
            case.name
        );
        let recorded_pids = std::fs::read_to_string(&pid_log)
            .unwrap_or_else(|error| panic!("{} must record its process tree: {error}", case.name));
        let pids = recorded_pids
            .lines()
            .map(|line| line.parse::<u32>().expect("fixture writes numeric pids"))
            .collect::<Vec<_>>();
        assert_eq!(pids.len(), 2, "{} child and descendant pids", case.name);
        assert_eq!(lifecycle.spawned_pid(), Some(pids[0]));
        #[cfg(target_os = "linux")]
        {
            for pid in pids {
                assert!(
                    !linux_process_is_running(pid),
                    "{} left process {pid} running",
                    case.name
                );
            }
        }
    }
}

#[test]
fn reload_executes_pinned_candidate_bytes_when_discovery_path_changes() {
    let workspace = tempfile::tempdir().expect("create pinned fixture workspace");
    let launches = workspace.path().join("launches");
    let v1 = r#"#!/bin/sh
printf '%s\n' v1 >> "$1"
read -r initialize
printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{"type":"Initialized","data":{"tools":[{"name":"run","description":"reload fixture","schema_json":"{}"}],"events":[],"capabilities":[]}}}'
read -r invoke
if [ "$(wc -l < "$1")" -eq 1 ]; then exit 23; fi
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"type":"ToolResult","data":{"label":"v1"}}}'
read -r shutdown
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"type":"Ack"}}'
"#;
    let (manifest, pinned) = pin_supervisor_fixture(
        workspace.path(),
        "pinned_reload",
        v1,
        vec![launches.display().to_string()],
        true,
    );
    let pinned_path = pinned.path().to_owned();
    let pinned_build = pinned.build_id().clone();
    let prepared_launches = workspace.path().join("prepared-launches");
    let prepared_script = r#"#!/bin/sh
printf '%s\n' prepared >> "$1"
read -r initialize
printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{"type":"Initialized","data":{"tools":[{"name":"initialized_tool","description":"raw init tool","schema_json":"{}"}],"events":[],"capabilities":["index_get","request_format"]}}}'
read -r shutdown
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"type":"Ack"}}'
"#;
    let (mut prepared_manifest, prepared_pinned) = pin_supervisor_fixture(
        workspace.path(),
        "prepared_transfer",
        prepared_script,
        vec![prepared_launches.display().to_string()],
        true,
    );
    let prepared_build = prepared_pinned.build_id().clone();
    prepared_manifest.tools = vec![ToolDecl {
        name: "validated_source_tool".to_owned(),
        description: "source-only declaration".to_owned(),
        schema_json: "{}".to_owned(),
    }];
    prepared_manifest.capabilities = CapabilitiesSection {
        required: vec!["index_get".to_owned()],
    };
    let preparation_supervisor = ExtensionSupervisor::new(
        prepared_manifest.clone(),
        make_deps(),
        Some(Duration::from_secs(2)),
        None,
    );
    let mut prepared = preparation_supervisor
        .prepare_reload_candidate(
            prepared_manifest.clone(),
            prepared_pinned,
            ExtensionProcessGeneration::new(8),
            Instant::now() + Duration::from_secs(2),
            &crate::domain::NeverCancelled,
        )
        .expect("prepared candidate must retain its live initialized sidecar");
    let raw_initialized = {
        let (source_manifest, raw_initialized) = prepared.contract_source();
        assert_eq!(source_manifest, &prepared_manifest);
        assert_eq!(raw_initialized.tools[0].name, "initialized_tool");
        assert_eq!(
            raw_initialized.capabilities,
            vec![Capability::IndexGet, Capability::RequestFormat]
        );
        raw_initialized.clone()
    };
    assert!(
        prepared.is_alive(),
        "prepared candidate must expose liveness"
    );
    let prepared_routing = prepared.routing_instance();
    let activation_control = prepared.control();
    assert!(
        !activation_control.is_active(),
        "catch-up must use the still mutation-denied prepared instance"
    );
    let prepared_generation = Box::new(prepared).into_generation();
    assert!(
        !activation_control.is_active(),
        "into_generation must not enable mutation before the slot swap"
    );
    assert!(Arc::ptr_eq(
        &prepared_routing,
        &prepared_generation.routing_instance()
    ));
    assert_eq!(prepared_generation.build_id(), &prepared_build);
    assert_eq!(
        prepared_generation.generation(),
        ExtensionProcessGeneration::new(8)
    );
    assert_eq!(
        prepared_generation.contract_source(),
        Some((prepared_manifest.clone(), raw_initialized.clone()))
    );
    let active_generation = ExtensionGeneration::new(
        Box::new(ExtensionSupervisor::new(
            prepared_manifest.clone(),
            make_deps(),
            Some(Duration::from_secs(2)),
            None,
        )),
        ExtensionBuildId::from_digest([3; 32]),
        ExtensionProcessGeneration::new(7),
    );
    let mut registry = ExtensionRegistry::new();
    registry
        .register_generation(active_generation)
        .expect("register active generation");
    let slot =
        ExtensionHostPort::extension_slot(&registry, &ExtensionId::new(&prepared_manifest.name))
            .expect("registered reloadable slot");
    let token = slot
        .try_begin_reload(ExtensionProcessGeneration::new(7))
        .expect("begin reload");
    slot.pause_admission(&token).expect("pause admission");
    slot.wait_for_drain(
        &token,
        Instant::now() + Duration::from_secs(1),
        &crate::domain::NeverCancelled,
    )
    .expect("drain active generation");
    let retired = match slot.commit_generation(token, prepared_generation) {
        Ok(retired) => retired,
        Err(_) => panic!("atomically swap prepared generation"),
    };
    assert!(
        activation_control.is_active(),
        "mutation is enabled by the successful slot swap"
    );
    let lease = slot
        .acquire_call(&crate::domain::NeverCancelled)
        .expect("route through replacement");
    assert!(Arc::ptr_eq(&prepared_routing, &lease.routing_instance()));
    assert_eq!(lease.generation(), ExtensionProcessGeneration::new(8));
    let fault = lease
        .routing_instance()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .call_tool(
            "initialized_tool",
            json!({}),
            &crate::domain::NeverCancelled,
        )
        .expect_err("the prepared fixture returns a non-tool response after activation");
    assert!(matches!(fault, ExtensionCallError::Fault(_)));
    drop(lease);
    let restarted = slot
        .acquire_call(&crate::domain::NeverCancelled)
        .expect("route through the supervised replacement");
    assert_eq!(
        restarted.generation(),
        ExtensionProcessGeneration::new(9),
        "an activated candidate fault must publish a new process generation"
    );
    assert!(
        Arc::ptr_eq(&prepared_routing, &restarted.routing_instance()),
        "supervision must retain the committed ordered route owner"
    );
    drop(restarted);
    retired
        .shutdown_until(Instant::now() + Duration::from_secs(2))
        .expect("retired active generation must shut down");
    let replacement = registry
        .extension_slot(&ExtensionId::new(&prepared_manifest.name))
        .expect("replacement slot remains registered");
    replacement.stop();
    // Take ownership through the registry drop path after the process is reaped.
    drop(registry);
    // The prepared pinned artifact is released by final generation retirement.
    // Explicit shutdown below uses the same routing instance proven above.
    prepared_routing
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .shutdown_until(Instant::now() + Duration::from_secs(2))
        .expect("transferred prepared candidate must shut down its original sidecar");
    std::fs::write(
        workspace.path().join("pinned_reload/sidecar"),
        "#!/bin/sh\nprintf '%s\\n' v2 >> \"$1\"\nexit 91\n",
    )
    .expect("replace discovery source after pinning");

    let mut supervisor = ExtensionSupervisor::new_pinned(
        manifest,
        make_deps(),
        Some(Duration::from_secs(2)),
        None,
        pinned,
    );
    assert!(
        !launches.exists(),
        "lazy pinned construction must not spawn"
    );
    assert!(
        pinned_path.exists(),
        "lazy supervisor must retain the artifact"
    );

    assert!(matches!(
        supervisor.call_tool("run", json!({}), &crate::domain::NeverCancelled),
        Err(ExtensionCallError::Fault(ExtensionFault::Crashed { .. }))
    ));
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(
        supervisor
            .call_tool("run", json!({}), &crate::domain::NeverCancelled)
            .expect("pinned supervisor restarts after backoff"),
        json!({"label": "v1"})
    );
    assert_eq!(
        std::fs::read_to_string(&launches).expect("read launch labels"),
        "v1\nv1\n"
    );
    assert!(pinned_path.ends_with(pinned_build.as_str()));
    assert!(
        pinned_path.exists(),
        "artifact remains owned while child is live"
    );

    supervisor.shutdown();
    drop(supervisor);
    assert!(
        !pinned_path.exists(),
        "artifact drops only after final reap"
    );
}

#[test]
fn candidate_preparation_and_retirement_return_exact_typed_errors() {
    let sensitive_errors = [
        CandidatePreparationError::Spawn(ExtensionFault::ProtocolError {
            message: "PRIVATE_EXECUTABLE_PATH PRIVATE_ARGV_SECRET".to_owned(),
        }),
        CandidatePreparationError::Initialize(ExtensionFault::ProtocolError {
            message: "PRIVATE_INITIALIZE_PARAMS".to_owned(),
        }),
        CandidatePreparationError::InitializeTimeout(extension_protocol::TimeoutDetail {
            operation: "PRIVATE_OPERATION".to_owned(),
            layer: "PRIVATE_LAYER".to_owned(),
            budget_ms: 1,
        }),
        CandidatePreparationError::Protocol(extension_protocol::ProtocolError {
            code: -32600,
            message: "PRIVATE_PROTOCOL_FRAME".to_owned(),
            data: Some(json!({"secret": "PRIVATE_WORKSPACE_DATA"})),
        }),
        CandidatePreparationError::Cleanup(ExtensionFault::ProtocolError {
            message: "PRIVATE_CLEANUP_PATH".to_owned(),
        }),
    ];
    for error in sensitive_errors {
        assert!(!format!("{error}").contains("PRIVATE_"));
        assert!(
            !format!("{error:?}").contains("PRIVATE_"),
            "Debug formatting must redact candidate error payloads"
        );
    }

    let workspace = tempfile::tempdir().expect("create typed-error workspace");
    let (spawn_manifest, spawn_pinned) = pin_supervisor_fixture(
        workspace.path(),
        "spawn_failure",
        "#!/bin/sh\nexit 0\n",
        vec!["PRIVATE_ARGV_SECRET".to_owned()],
        false,
    );
    let supervisor =
        ExtensionSupervisor::new(spawn_manifest.clone(), make_deps(), None::<Duration>, None);
    let spawn_error = supervisor
        .prepare_reload_candidate(
            spawn_manifest,
            spawn_pinned,
            ExtensionProcessGeneration::new(1),
            Instant::now() + Duration::from_secs(1),
            &crate::domain::NeverCancelled,
        )
        .err()
        .expect("non-executable pinned artifact must fail at spawn");
    assert!(matches!(spawn_error, CandidatePreparationError::Spawn(_)));
    assert_eq!(
        spawn_error.to_string(),
        "reload candidate preparation failed"
    );
    assert!(!spawn_error.to_string().contains("PRIVATE_ARGV_SECRET"));

    let crash_root = tempfile::tempdir().expect("create initialization crash fixture");
    let (crash_manifest, crash_pinned) = pin_supervisor_fixture(
        crash_root.path(),
        "initialization_crash",
        "#!/bin/sh\nread -r initialize\nexit 23\n",
        vec![],
        true,
    );
    let crash_adapter = SidecarReloadCandidateAdapter::with_ports(
        Arc::new(ScriptedReloadSource {
            result: Mutex::new(Some(Ok((crash_manifest, crash_pinned)))),
        }),
        crash_root.path().join("staging"),
        Arc::new(RealCandidatePreparer { deps: make_deps() }),
    );
    let crash_result = run_public_reload_rejection(crash_adapter);
    assert_eq!(crash_result.status, ReloadStatus::Rejected);
    assert_eq!(
        crash_result.reason,
        Some(ReloadReason::CandidateCrashed),
        "a real process crash before Initialized must retain crash identity"
    );

    let malformed_root = tempfile::tempdir().expect("create protocol fixture workspace");
    let (protocol_manifest, protocol_pinned) = pin_supervisor_fixture(
        malformed_root.path(),
        "protocol_failure",
        "#!/bin/sh\nread -r initialize\nprintf '%s\\n' 'not-json'\n",
        vec![],
        true,
    );
    let protocol_error = supervisor
        .prepare_reload_candidate(
            protocol_manifest,
            protocol_pinned,
            ExtensionProcessGeneration::new(2),
            Instant::now() + Duration::from_secs(1),
            &crate::domain::NeverCancelled,
        )
        .err()
        .expect("malformed initialization frame must be a protocol error");
    assert!(matches!(
        protocol_error,
        CandidatePreparationError::Protocol(_)
    ));

    struct CleanupFailure {
        manifest: ExtensionManifest,
        calls: Arc<AtomicUsize>,
    }

    impl ExtensionInstance for CleanupFailure {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn call_tool(
            &mut self,
            _name: &str,
            _params: serde_json::Value,
            _cancellation: &dyn CancellationSignal,
        ) -> Result<serde_json::Value, ExtensionCallError> {
            unreachable!("retirement must not invoke a tool")
        }

        fn deliver_event(
            &mut self,
            _event: extension_protocol::Event,
        ) -> Result<(), ExtensionFault> {
            unreachable!("retirement must not deliver an event")
        }

        fn shutdown(&mut self) {
            unreachable!("retirement must use the absolute-deadline operation")
        }

        fn shutdown_until(&mut self, _deadline: Instant) -> Result<(), ExtensionFault> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(ExtensionFault::Crashed { code: Some(9) })
        }
    }

    let cleanup_calls = Arc::new(AtomicUsize::new(0));
    let generation = ExtensionGeneration::new(
        Box::new(CleanupFailure {
            manifest: make_manifest("unused-cleanup-fixture"),
            calls: cleanup_calls.clone(),
        }),
        ExtensionBuildId::from_digest([7; 32]),
        ExtensionProcessGeneration::new(3),
    );
    assert_eq!(
        supervisor
            .retire_generation(generation, Instant::now() + Duration::from_millis(50))
            .expect_err("bounded retirement failure must stay typed"),
        CandidatePreparationError::Cleanup(ExtensionFault::Crashed { code: Some(9) })
    );
    assert_eq!(cleanup_calls.load(Ordering::SeqCst), 1);

    let source_mappings = [
        (
            ReloadSourceError::UnknownExtension,
            ReloadReason::UnknownExtension,
        ),
        (ReloadSourceError::Disabled, ReloadReason::Disabled),
        (
            ReloadSourceError::IdentityChanged,
            ReloadReason::ContractMismatch(
                crate::application::extension_reload::ContractField::Identity,
            ),
        ),
        (
            ReloadSourceError::SourceUnreadable {
                path_class: "PRIVATE_SOURCE_PATH",
            },
            ReloadReason::CandidateInitializeFailed,
        ),
        (
            ReloadSourceError::ManifestInvalid {
                field: "PRIVATE_MANIFEST_FIELD",
            },
            ReloadReason::CandidateInitializeFailed,
        ),
        (
            ReloadSourceError::CommandResolutionFailed {
                field: "PRIVATE_ARGV_SECRET",
            },
            ReloadReason::CandidateInitializeFailed,
        ),
        (
            ReloadSourceError::ExecutableUnreadable {
                path_class: "PRIVATE_EXECUTABLE_PATH",
            },
            ReloadReason::CandidateInitializeFailed,
        ),
        (
            ReloadSourceError::SnapshotIo {
                operation: "PRIVATE_WORKSPACE_DATA",
            },
            ReloadReason::CandidateInitializeFailed,
        ),
        (
            ReloadSourceError::SnapshotPublish {
                operation: "PRIVATE_SNAPSHOT_PATH",
            },
            ReloadReason::CandidateInitializeFailed,
        ),
    ];
    for (source_error, expected_reason) in source_mappings {
        let staging = tempfile::tempdir().expect("source mapping staging directory");
        let adapter = SidecarReloadCandidateAdapter::with_ports(
            Arc::new(ScriptedReloadSource {
                result: Mutex::new(Some(Err(source_error))),
            }),
            staging.path().to_owned(),
            Arc::new(UnreachableCandidatePreparer),
        );
        let result = run_public_reload_rejection(adapter);
        assert_eq!(result.status, ReloadStatus::Rejected);
        assert_eq!(result.reason, Some(expected_reason));
        assert!(
            !format!("{result:?}").contains("PRIVATE_"),
            "public reload result must not expose source details"
        );
    }

    let preparation_mappings = [
        (
            CandidatePreparationError::Spawn(ExtensionFault::ProtocolError {
                message: "PRIVATE_EXECUTABLE_PATH".to_owned(),
            }),
            ReloadReason::CandidateCrashed,
        ),
        (
            CandidatePreparationError::Initialize(ExtensionFault::ProtocolError {
                message: "PRIVATE_INITIALIZE_PARAMS".to_owned(),
            }),
            ReloadReason::CandidateInitializeFailed,
        ),
        (
            CandidatePreparationError::InitializeTimeout(extension_protocol::TimeoutDetail {
                operation: "PRIVATE_OPERATION".to_owned(),
                layer: "PRIVATE_LAYER".to_owned(),
                budget_ms: 1,
            }),
            ReloadReason::CandidateInitializeTimedOut,
        ),
        (
            CandidatePreparationError::Exited,
            ReloadReason::CandidateExited,
        ),
        (
            CandidatePreparationError::Protocol(extension_protocol::ProtocolError {
                code: -32600,
                message: "PRIVATE_PROTOCOL_FRAME".to_owned(),
                data: Some(json!({"secret": "PRIVATE_WORKSPACE_DATA"})),
            }),
            ReloadReason::CandidateInitializeFailed,
        ),
        (
            CandidatePreparationError::MutationDenied,
            ReloadReason::MutationDenied,
        ),
        (
            CandidatePreparationError::Cleanup(ExtensionFault::ProtocolError {
                message: "PRIVATE_CLEANUP_PATH".to_owned(),
            }),
            ReloadReason::CleanupFailed,
        ),
    ];
    for (index, (preparation_error, expected_reason)) in
        preparation_mappings.into_iter().enumerate()
    {
        let mapping_root = tempfile::tempdir().expect("candidate mapping source");
        let name = format!("candidate_mapping_{index}");
        let (manifest, pinned) = pin_supervisor_fixture(
            mapping_root.path(),
            &name,
            "#!/bin/sh\nexit 0\n",
            Vec::new(),
            true,
        );
        let adapter = SidecarReloadCandidateAdapter::with_ports(
            Arc::new(ScriptedReloadSource {
                result: Mutex::new(Some(Ok((manifest, pinned)))),
            }),
            mapping_root.path().join("staging"),
            Arc::new(ScriptedCandidatePreparer {
                error: Mutex::new(Some(preparation_error)),
            }),
        );
        let result = run_public_reload_rejection(adapter);
        assert_eq!(result.status, ReloadStatus::Rejected);
        assert_eq!(result.reason, Some(expected_reason));
        assert!(
            !format!("{result:?}").contains("PRIVATE_"),
            "public reload result must not expose preparation details"
        );
    }
}

#[cfg(feature = "startup-test-hooks")]
#[test]
fn candidate_spawn_milestone_is_recorded_at_the_launch_boundary() {
    let control = tempfile::tempdir().expect("create milestone control directory");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--ignored")
        .arg("--exact")
        .arg("adapters::extension::supervisor_tests::candidate_spawn_milestone_logging_helper")
        .arg("--nocapture")
        .env("TOWER_TEST_HELPER_CONTROL_DIR", control.path())
        .output()
        .expect("run isolated milestone helper");
    assert!(
        output.status.success(),
        "candidate milestone helper failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let milestones = std::fs::read_to_string(control.path().join("host_reload.jsonl"))
        .expect("read candidate milestones")
        .lines()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert_eq!(
        milestones,
        vec![
            r#"{"milestone":"source_read"}"#,
            r#"{"milestone":"pin"}"#,
            r#"{"milestone":"spawn"}"#,
        ],
        "spawn must be the final recorded milestone immediately before the launch attempt"
    );
}

#[cfg(feature = "startup-test-hooks")]
#[test]
#[ignore = "isolated helper invoked by candidate_spawn_milestone_is_recorded_at_the_launch_boundary"]
fn candidate_spawn_milestone_logging_helper() {
    let workspace = tempfile::tempdir().expect("create milestone workspace");
    let extension_dir = workspace.path().join("spawn-milestone");
    std::fs::create_dir_all(&extension_dir).expect("create extension directory");
    let executable = extension_dir.join("sidecar");
    std::fs::write(&executable, "#!/bin/sh\nexit 17\n").expect("write launch fixture");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o751))
            .expect("make launch fixture executable");
    }
    let manifest = ExtensionManifest {
        name: "spawn-milestone".to_owned(),
        version: "0.1.0".to_owned(),
        command: vec!["./sidecar".to_owned()],
        activation: Activation::Lazy,
        tools: Vec::new(),
        events: EventsSection::default(),
        capabilities: CapabilitiesSection::default(),
        reload: extension_protocol::ReloadPolicy::Stateless,
    };
    std::fs::write(
        extension_dir.join("extension.toml"),
        toml::to_string(&manifest).expect("serialize launch manifest"),
    )
    .expect("write launch manifest");
    let catalog = Arc::new(load_extensions_with_register(
        &[workspace.path().to_owned()],
        make_deps(),
        None::<Duration>,
        &[],
        &ExtensionInitConfigMap::new(),
        |_, _, _| {},
    ));
    let adapter = SidecarReloadCandidateAdapter::new(
        catalog,
        workspace.path().join("pins"),
        make_deps(),
        Some(Duration::from_secs(1)),
        None,
    );
    let result = crate::application::extension_reload::ReloadCandidatePort::prepare(
        &adapter,
        &ExtensionId::new("spawn-milestone"),
        ExtensionProcessGeneration::new(2),
        Instant::now() + Duration::from_secs(1),
        &crate::domain::NeverCancelled,
    );
    assert!(
        result.is_err(),
        "launch fixture must fail after spawn attempt"
    );
}
