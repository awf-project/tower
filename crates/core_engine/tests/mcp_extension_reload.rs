#![cfg(feature = "startup-test-hooks")]

#[allow(dead_code)]
#[path = "support/reload.rs"]
mod reload;

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use core_engine::adapters::cli::GlobalOpts;
use core_engine::adapters::config::TowerConfig;
use core_engine::adapters::daemon::engine::{build_early_context, start_workspace_preparation};
use core_engine::adapters::daemon::socket::WorkspaceDaemonOwner;
use core_engine::adapters::mcp::extension_merged_registry::ReadinessAwareRegistry;
use core_engine::adapters::mcp::registry::ToolRegistry;
use core_engine::domain::NeverCancelled;
use core_engine::domain::extension_host::ExtensionId;
use core_engine::ports::ExtensionHostPort;
use extension_protocol::PROTOCOL_VERSION;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;

const PROCESS_TIMEOUT: Duration = Duration::from_secs(5);
const NO_FRAME_WINDOW: Duration = Duration::from_millis(150);
const REQUEST_SENTINEL: &str = "private-request-sentinel";
const PATH_SENTINEL: &str = "private/workspace/path-sentinel.rs";
const SECRET_SENTINEL: &str = "private-secret-sentinel";
const ARGV_SENTINEL: &str = "argvsentinel";

struct FixtureProcess {
    child: Child,
    stdin: ChildStdin,
    frames: Receiver<Result<Value, String>>,
    stderr_path: PathBuf,
    exited: bool,
}

impl FixtureProcess {
    fn spawn(
        control_root: &Path,
        control_id: &str,
        scenario: &str,
        gate: Option<&str>,
        label: &str,
    ) -> Self {
        let binary = workspace_root().join("target/debug/test_helper_extension");
        assert!(
            binary.is_file(),
            "build test_helper_extension before running this process test: {}",
            binary.display()
        );
        let mut command = Command::new(binary);
        command
            .arg("--scenario")
            .arg(scenario)
            .arg("--label")
            .arg(label)
            .arg("--control-id")
            .arg(control_id)
            .env("TOWER_TEST_HELPER_CONTROL_DIR", control_root)
            .env("TOWER_TEST_HELPER_SCENARIO", "tool_change")
            .env("TOWER_TEST_HELPER_GATE", "deliverEvent")
            .env("TOWER_TEST_HELPER_BUILD_LABEL", "environment-label")
            .env("TOWER_TEST_HELPER_SECRET_SENTINEL", SECRET_SENTINEL);
        if let Some(gate) = gate {
            command.arg("--gate").arg(gate);
        } else {
            command.arg("--gate").arg("none");
        }
        Self::start(command, control_root, control_id)
    }

    fn spawn_from_environment(
        control_root: &Path,
        control_id: &str,
        scenario: &str,
        gate: &str,
        label: &str,
    ) -> Self {
        let binary = workspace_root().join("target/debug/test_helper_extension");
        let mut command = Command::new(binary);
        command
            .arg("--control-id")
            .arg(control_id)
            .env("TOWER_TEST_HELPER_CONTROL_DIR", control_root)
            .env("TOWER_TEST_HELPER_SCENARIO", scenario)
            .env("TOWER_TEST_HELPER_GATE", gate)
            .env("TOWER_TEST_HELPER_BUILD_LABEL", label)
            .env("TOWER_TEST_HELPER_SECRET_SENTINEL", SECRET_SENTINEL);
        Self::start(command, control_root, control_id)
    }

    fn spawn_unscoped(control_root: &Path) -> Self {
        let binary = workspace_root().join("target/debug/test_helper_extension");
        let mut command = Command::new(binary);
        command
            .env("TOWER_TEST_HELPER_CONTROL_DIR", control_root)
            .env("TOWER_TEST_HELPER_BUILD_LABEL", "legacy-label");
        Self::start(command, control_root, "legacy")
    }

    fn start(mut command: Command, control_root: &Path, control_id: &str) -> Self {
        let stderr_path = control_root.join(format!("{control_id}.stderr"));
        let stderr = fs::File::create(&stderr_path).expect("create fixture stderr capture");
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr));
        let mut child = command.spawn().expect("spawn cooperative test helper");
        let stdin = child.stdin.take().expect("fixture stdin");
        let stdout = child.stdout.take().expect("fixture stdout");
        let (frame_tx, frames) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let frame = line
                    .map_err(|error| format!("fixture stdout read failed: {error}"))
                    .and_then(|line| {
                        serde_json::from_str(&line).map_err(|error| {
                            format!("fixture emitted invalid JSON {line:?}: {error}")
                        })
                    });
                if frame_tx.send(frame).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            frames,
            stderr_path,
            exited: false,
        }
    }

    fn id(&self) -> u32 {
        self.child.id()
    }

    fn send(&mut self, frame: Value) {
        writeln!(self.stdin, "{frame}").expect("write fixture request");
        self.stdin.flush().expect("flush fixture request");
    }

    fn recv(&mut self) -> Value {
        let frame = self
            .frames
            .recv_timeout(PROCESS_TIMEOUT)
            .unwrap_or_else(|error| {
                panic!(
                    "fixture response unavailable: {error}; stderr: {}",
                    fs::read_to_string(&self.stderr_path).unwrap_or_default()
                )
            })
            .unwrap_or_else(|error| panic!("{error}"));
        assert_frame_is_private(&frame);
        frame
    }

    fn assert_no_frame(&self) {
        assert!(
            self.frames.recv_timeout(NO_FRAME_WINDOW).is_err(),
            "fixture emitted a frame before its causal release"
        );
    }

    fn assert_running(&mut self) {
        assert!(
            self.child
                .try_wait()
                .expect("poll fixture process")
                .is_none(),
            "fixture exited before its causal release; stderr: {}",
            fs::read_to_string(&self.stderr_path).unwrap_or_default()
        );
    }

    fn wait_for_exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + PROCESS_TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().expect("poll fixture process") {
                self.exited = true;
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "fixture {} did not exit; stderr: {}",
                self.child.id(),
                fs::read_to_string(&self.stderr_path).unwrap_or_default()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn shutdown(&mut self, request_id: u64) {
        self.send(request(request_id, "shutdown", json!({})));
        let response = self.recv();
        assert_eq!(response["id"], request_id);
        assert_eq!(response.pointer("/result/type"), Some(&json!("Ack")));
        assert!(self.wait_for_exit().success());
    }
}

impl Drop for FixtureProcess {
    fn drop(&mut self) {
        if !self.exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates directory")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params})
}

fn initialize(id: u64) -> Value {
    request(
        id,
        "initialize",
        json!({"protocol_version": PROTOCOL_VERSION}),
    )
}

fn invoke_echo(id: u64, payload: Value) -> Value {
    request(id, "invokeTool", json!({"name":"echo", "params":payload}))
}

fn deliver_event(id: u64, sequence: u64) -> Value {
    request(
        id,
        "deliverEvent",
        json!({
            "type": "FileChanged",
            "generation": 41,
            "sequence": sequence,
            "path": PATH_SENTINEL,
        }),
    )
}

fn scoped(control_root: &Path, control_id: &str, marker: &str) -> PathBuf {
    control_root.join(control_id).join(marker)
}

fn wait_for_path(path: &Path) {
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "causal fixture marker was not published: {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn release(control_root: &Path, control_id: &str, marker: &str) {
    let path = scoped(control_root, control_id, marker);
    fs::write(&path, "release\n")
        .unwrap_or_else(|error| panic!("write causal release {}: {error}", path.display()));
}

fn assert_pid_marker(control_root: &Path, control_id: &str, expected: u32) {
    let path = scoped(control_root, control_id, "candidate_pid");
    wait_for_path(&path);
    let value = fs::read_to_string(path).expect("read candidate pid marker");
    assert_eq!(value.trim().parse::<u32>().unwrap(), expected);
}

fn initialized_data(frame: &Value) -> &Value {
    assert_eq!(frame.pointer("/result/type"), Some(&json!("Initialized")));
    &frame["result"]["data"]
}

fn assert_frame_is_private(frame: &Value) {
    let serialized = frame.to_string();
    for private in [
        REQUEST_SENTINEL,
        PATH_SENTINEL,
        SECRET_SENTINEL,
        ARGV_SENTINEL,
    ] {
        assert!(
            !serialized.contains(private),
            "fixture returned frame leaked {private:?}: {frame}"
        );
    }
}

fn initialize_normally(process: &mut FixtureProcess, request_id: u64) -> Value {
    process.send(initialize(request_id));
    let response = process.recv();
    assert_eq!(response["id"], request_id);
    initialized_data(&response);
    response
}

fn assert_normal_init_shape(data: &Value) {
    let tools = data["tools"].as_array().expect("initialized tools");
    assert!(tools.iter().any(|tool| tool["name"] == "echo"));
    assert_eq!(
        tools.iter().find(|tool| tool["name"] == "echo").unwrap()["description"],
        "Echo params back"
    );
    assert_eq!(
        tools.iter().find(|tool| tool["name"] == "echo").unwrap()["schema_json"],
        "{}"
    );
    assert!(
        data["events"]
            .as_array()
            .unwrap()
            .contains(&json!("event/fileChanged"))
    );
    assert!(
        data["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("log"))
    );
}

fn echo_tool_mut(data: &mut Value) -> &mut Value {
    data["tools"]
        .as_array_mut()
        .expect("initialized tools")
        .iter_mut()
        .find(|tool| tool["name"] == "echo")
        .expect("echo tool")
}

fn assert_only_capability_changed(baseline: &Value, candidate: &Value) {
    let expected: Vec<_> = baseline["capabilities"]
        .as_array()
        .expect("baseline capabilities")
        .iter()
        .filter(|capability| **capability != json!("log"))
        .cloned()
        .collect();
    assert_eq!(candidate["capabilities"], json!(expected));
    let mut normalized = candidate.clone();
    normalized["capabilities"] = baseline["capabilities"].clone();
    assert_eq!(
        normalized, *baseline,
        "capability scenario changed another field"
    );
}

fn assert_only_event_changed(baseline: &Value, candidate: &Value) {
    let expected: Vec<_> = baseline["events"]
        .as_array()
        .expect("baseline events")
        .iter()
        .filter(|event| **event != json!("event/fileChanged"))
        .cloned()
        .collect();
    assert_eq!(candidate["events"], json!(expected));
    let mut normalized = candidate.clone();
    normalized["events"] = baseline["events"].clone();
    assert_eq!(
        normalized, *baseline,
        "event scenario changed another field"
    );
}

fn assert_only_echo_field_changed(
    baseline: &Value,
    candidate: &Value,
    field: &str,
    expected: &str,
) {
    assert_eq!(
        candidate["tools"]
            .as_array()
            .expect("candidate tools")
            .iter()
            .find(|tool| tool["name"] == "echo")
            .expect("candidate echo tool")[field],
        expected
    );
    let mut normalized = candidate.clone();
    let mut baseline_copy = baseline.clone();
    echo_tool_mut(&mut normalized)[field] = echo_tool_mut(&mut baseline_copy)[field].clone();
    assert_eq!(
        normalized, *baseline,
        "scenario changed another raw declaration"
    );
}

fn assert_only_echo_description_changed(baseline: &Value, candidate: &Value) {
    let description = candidate["tools"]
        .as_array()
        .expect("candidate tools")
        .iter()
        .find(|tool| tool["name"] == "echo")
        .expect("candidate echo tool")["description"]
        .as_str()
        .expect("echo description");
    assert_ne!(description, "Echo params back");
    let mut normalized = candidate.clone();
    let mut baseline_copy = baseline.clone();
    echo_tool_mut(&mut normalized)["description"] =
        echo_tool_mut(&mut baseline_copy)["description"].clone();
    assert_eq!(
        normalized, *baseline,
        "description scenario changed another field"
    );
}

fn assert_only_echo_is_removed(baseline: &Value, candidate: &Value) {
    let expected: Vec<_> = baseline["tools"]
        .as_array()
        .expect("baseline tools")
        .iter()
        .filter(|tool| tool["name"] != "echo")
        .cloned()
        .collect();
    assert_eq!(candidate["tools"], json!(expected));
    let mut normalized = candidate.clone();
    normalized["tools"] = baseline["tools"].clone();
    assert_eq!(normalized, *baseline, "tool scenario changed another field");
}

fn assert_marker_value_shape(path: &Path, content: &str) {
    const MAX_MARKER_BYTES: usize = 256;
    assert!(
        !content.is_empty() && content.len() <= MAX_MARKER_BYTES,
        "marker must be nonempty and bounded: {}",
        path.display()
    );
    for token in content.split_whitespace() {
        if token.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let (key, value) = token.split_once('=').unwrap_or_else(|| {
            panic!(
                "marker contains an unstructured value {token:?}: {}",
                path.display()
            )
        });
        assert!(
            matches!(key, "pid" | "build" | "generation" | "sequence" | "status"),
            "marker has unsupported field {key:?}: {}",
            path.display()
        );
        assert!(
            !value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')),
            "marker has an invalid bounded {key} value: {}",
            path.display()
        );
    }
}

fn hashed_path(path: &str) -> String {
    Sha256::digest(path.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn run_gated_phase(
    control_root: &Path,
    control_id: &str,
    gate: &str,
    entered: &str,
    release_marker: &str,
) {
    let mut process =
        FixtureProcess::spawn(control_root, control_id, "normal", Some(gate), "gated");
    assert_pid_marker(control_root, control_id, process.id());
    match gate {
        "initialize" => process.send(initialize(1)),
        "invokeTool" => {
            initialize_normally(&mut process, 1);
            process.send(invoke_echo(2, json!({"request": REQUEST_SENTINEL})));
        }
        "deliverEvent" => {
            initialize_normally(&mut process, 1);
            process.send(deliver_event(2, 1));
        }
        other => panic!("unknown gate {other}"),
    }
    wait_for_path(&scoped(control_root, control_id, entered));
    process.assert_no_frame();
    release(control_root, control_id, release_marker);
    let response = process.recv();
    if gate == "initialize" {
        initialized_data(&response);
        wait_for_path(&scoped(control_root, control_id, "initialize_completed"));
    } else if gate == "invokeTool" {
        assert_eq!(response.pointer("/result/type"), Some(&json!("ToolResult")));
        assert_eq!(response["result"]["data"]["build_label"], "gated");
        assert_eq!(response["result"]["data"]["completion_ordinal"], 1);
        process.send(invoke_echo(3, json!({})));
        release(control_root, control_id, release_marker);
        let second = process.recv();
        assert_eq!(second["result"]["data"]["completion_ordinal"], 2);
    } else {
        assert_eq!(response.pointer("/result/type"), Some(&json!("Ack")));
    }
    process.shutdown(9);
}

fn read_all_artifacts(root: &Path) -> Vec<(PathBuf, String)> {
    fn visit(path: &Path, output: &mut Vec<(PathBuf, String)>) {
        for entry in fs::read_dir(path).expect("read control directory") {
            let entry = entry.expect("control directory entry");
            let path = entry.path();
            if path.is_dir() {
                visit(&path, output);
            } else {
                output.push((path.clone(), fs::read_to_string(&path).unwrap_or_default()));
            }
        }
    }
    let mut output = Vec::new();
    visit(root, &mut output);
    output
}

fn structural_records(artifacts: &[(PathBuf, String)]) -> Vec<Value> {
    artifacts
        .iter()
        .flat_map(|(_, content)| content.lines())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

struct ReloadManifestCase<'a> {
    control_id: &'a str,
    scenario: &'a str,
    gate: &'a str,
    identity: &'a str,
    reload: &'a str,
    permissions: &'a [&'a str],
}

fn write_reload_manifest(manifest: &Path, helper: &Path, case: &ReloadManifestCase<'_>) {
    let command = [
        helper.display().to_string(),
        "--scenario".to_owned(),
        case.scenario.to_owned(),
        "--gate".to_owned(),
        case.gate.to_owned(),
        "--label".to_owned(),
        case.control_id.to_owned(),
        "--control-id".to_owned(),
        case.control_id.to_owned(),
    ];
    let command = command
        .iter()
        .map(|part| format!("{part:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    let permissions = case
        .permissions
        .iter()
        .map(|permission| format!("{permission:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    fs::write(
        manifest,
        format!(
            r#"name = {:?}
version = "0.1.0"
command = [{command}]
activation = "eager"
reload = {:?}

[[tools]]
name = "echo"
description = "Echo params back"
schema_json = "{{}}"

[events]
subscribe = ["event/fileIndexed"]

[capabilities]
required = [{permissions}]
"#,
            case.identity, case.reload,
        ),
    )
    .expect("write retained reload manifest");
}

fn call_public_reload(registry: &mut ReadinessAwareRegistry) -> Value {
    registry
        .call(
            "tower_extension_reload",
            json!({"extension":"test_helper"}),
            &NeverCancelled,
        )
        .expect("public reload route returns a structured outcome")
}

fn wait_for_host_milestone(control: &Path, milestone: &str) {
    let log = control.join("host_reload.jsonl");
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        let contents = fs::read_to_string(&log).unwrap_or_default();
        if contents
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .any(|record| record["milestone"] == milestone)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "host never emitted {milestone}: {contents}; artifacts: {:?}",
            read_all_artifacts(control)
        );
        thread::yield_now();
    }
}

fn wait_for_pid_exit(pid: u32) {
    let proc_path = PathBuf::from(format!("/proc/{pid}"));
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        if !proc_path.exists() {
            return;
        }
        let exited = fs::read_to_string(proc_path.join("stat"))
            .ok()
            .and_then(|stat| stat.rsplit_once(") ").map(|(_, fields)| fields.to_owned()))
            .and_then(|fields| fields.chars().next())
            .is_some_and(|state| state == 'Z');
        if exited {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "candidate process {pid} did not exit"
        );
        thread::yield_now();
    }
}

#[test]
#[ignore = "isolated helper for the real host reload boundary"]
fn cooperative_reload_fixture_host_boundary_process_helper() {
    let control = PathBuf::from(
        std::env::var_os("TOWER_TEST_HELPER_CONTROL_DIR")
            .expect("parent supplies isolated host-boundary controls"),
    );
    let workspace = TempDir::new().expect("create isolated reload workspace");
    let extension_dir = workspace.path().join(".tower/extensions/test_helper");
    fs::create_dir_all(&extension_dir).expect("create retained extension directory");
    let manifest = extension_dir.join("extension.toml");
    let helper = workspace_root().join("target/debug/test_helper_extension");
    let baseline_permissions = ["read_file", "index_get", "index_put", "log"];
    write_reload_manifest(
        &manifest,
        &helper,
        &ReloadManifestCase {
            control_id: "active",
            scenario: "normal",
            gate: "invokeTool",
            identity: "test_helper",
            reload: "stateless",
            permissions: &baseline_permissions,
        },
    );

    let config: TowerConfig = toml::from_str(
        "[extensions.reload]\noperation_timeout_secs = 10\ninitialize_timeout_secs = 5\ndrain_timeout_secs = 5\nevent_buffer_capacity = 32\n",
    )
    .expect("parse reload configuration");
    let owner = WorkspaceDaemonOwner::acquire(workspace.path()).expect("own reload workspace");
    let opts = GlobalOpts {
        workspace_dir: Some(workspace.path().to_path_buf()),
        extensions_dir: Some(workspace.path().join(".tower/extensions")),
    };
    let context = Arc::new(
        build_early_context(&opts, config, &owner).expect("build real reload daemon context"),
    );
    let prepared = start_workspace_preparation(Arc::clone(&context))
        .expect("start reload workspace preparation")
        .join()
        .expect("prepare active real sidecar");
    let mut public = ReadinessAwareRegistry::new(Arc::clone(&context));

    let mismatch_rows = [
        (
            "identity",
            "normal",
            "other_helper",
            "stateless",
            &baseline_permissions[..],
        ),
        (
            "reload_policy",
            "normal",
            "test_helper",
            "unsupported",
            &baseline_permissions[..],
        ),
        (
            "permissions",
            "normal",
            "test_helper",
            "stateless",
            &baseline_permissions[..3],
        ),
        (
            "capabilities",
            "capability_change",
            "test_helper",
            "stateless",
            &baseline_permissions[..],
        ),
        (
            "events",
            "event_change",
            "test_helper",
            "stateless",
            &baseline_permissions[..],
        ),
        (
            "tool_description",
            "description_change",
            "test_helper",
            "stateless",
            &baseline_permissions[..],
        ),
        (
            "tool_schema",
            "schema_change",
            "test_helper",
            "stateless",
            &baseline_permissions[..],
        ),
        (
            "tool_schema",
            "malformed_schema",
            "test_helper",
            "stateless",
            &baseline_permissions[..],
        ),
        (
            "tool_set",
            "tool_change",
            "test_helper",
            "stateless",
            &baseline_permissions[..],
        ),
    ];
    for (field, scenario, identity, reload, permissions) in mismatch_rows {
        let control_id = field.replace('_', "");
        write_reload_manifest(
            &manifest,
            &helper,
            &ReloadManifestCase {
                control_id: &control_id,
                scenario,
                gate: "none",
                identity,
                reload,
                permissions,
            },
        );
        let response = call_public_reload(&mut public);
        assert_eq!(response["outcome"], "rejected", "{field}: {response}");
        assert_eq!(
            response["reason"]["code"], "contract_mismatch",
            "{field}: {response}"
        );
        assert_eq!(response["reason"]["field"], field, "{field}: {response}");
    }

    write_reload_manifest(
        &manifest,
        &helper,
        &ReloadManifestCase {
            control_id: "mutationhost",
            scenario: "mutation_during_initialize",
            gate: "none",
            identity: "test_helper",
            reload: "stateless",
            permissions: &baseline_permissions,
        },
    );
    let mutation = call_public_reload(&mut public);
    wait_for_path(&scoped(&control, "mutationhost", "mutation_attempted"));
    assert_eq!(mutation["outcome"], "rejected", "{mutation}");
    assert_eq!(mutation["reason"]["code"], "mutation_denied", "{mutation}");

    let active_registry = prepared.extension_registry();
    let old_call = thread::spawn(move || {
        active_registry
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .invoke_extension(
                &ExtensionId::new("test_helper"),
                "echo",
                json!({"request":REQUEST_SENTINEL}),
                &NeverCancelled,
            )
    });
    wait_for_path(&scoped(&control, "active", "invoke_tool_entered"));

    write_reload_manifest(
        &manifest,
        &helper,
        &ReloadManifestCase {
            control_id: "exitcandidate",
            scenario: "exit_after_initialize",
            gate: "none",
            identity: "test_helper",
            reload: "stateless",
            permissions: &baseline_permissions,
        },
    );
    let reload_context = Arc::clone(&context);
    let (reload_result_tx, reload_result_rx) = mpsc::channel();
    let reload = thread::spawn(move || {
        let result = call_public_reload(&mut ReadinessAwareRegistry::new(reload_context));
        let _ = reload_result_tx.send(result.clone());
        result
    });
    let candidate_pid_path = scoped(&control, "exitcandidate", "candidate_pid");
    let candidate_deadline = Instant::now() + PROCESS_TIMEOUT;
    while !candidate_pid_path.exists() {
        if let Ok(result) = reload_result_rx.try_recv() {
            panic!("reload completed before exit candidate started: {result}");
        }
        assert!(
            Instant::now() < candidate_deadline,
            "exit candidate did not start; host evidence: {}",
            fs::read_to_string(control.join("host_reload.jsonl")).unwrap_or_default()
        );
        thread::yield_now();
    }
    let candidate_pid = fs::read_to_string(&candidate_pid_path)
        .expect("candidate pid marker")
        .parse::<u32>()
        .expect("numeric candidate pid");
    wait_for_host_milestone(&control, "admission_pause_entered");
    release(&control, "exitcandidate", "exit_release");
    wait_for_path(&scoped(&control, "exitcandidate", "exit_after_initialize"));
    wait_for_pid_exit(candidate_pid);
    release(&control, "active", "invoke_tool_release");
    let old_result = old_call
        .join()
        .expect("old call thread joins")
        .expect("old call completes");
    assert_eq!(old_result["build_label"], "active");
    let exit = reload.join().expect("public exit reload joins");
    assert_eq!(exit["outcome"], "rejected", "{exit}");
    assert_eq!(exit["reason"]["code"], "candidate_exited", "{exit}");
    wait_for_host_milestone(&control, "admission_resumed");

    write_reload_manifest(
        &manifest,
        &helper,
        &ReloadManifestCase {
            control_id: "eventhost",
            scenario: "normal",
            gate: "none",
            identity: "test_helper",
            reload: "stateless",
            permissions: &baseline_permissions,
        },
    );
    let activated = call_public_reload(&mut public);
    assert_eq!(activated["outcome"], "activated", "{activated}");
    let generation = activated["active_generation"]
        .as_str()
        .expect("activated generation is a string")
        .parse::<u64>()
        .expect("activated generation is numeric");
    let event_path = "real-host-event.rs";
    public
        .call(
            "tower_create_file",
            json!({"path": event_path, "content": "fn real_host_event() {}\n"}),
            &NeverCancelled,
        )
        .expect("create a file through the real public host route");
    let indexed = prepared
        .state()
        .read()
        .unwrap_or_else(|poison| poison.into_inner())
        .workspace
        .read()
        .unwrap_or_else(|poison| poison.into_inner())
        .snapshot()
        .files
        .into_iter()
        .find(|file| file.path.as_str() == event_path)
        .expect("created file is indexed");
    prepared
        .extension_registry()
        .read()
        .unwrap_or_else(|poison| poison.into_inner())
        .on_file_indexed(indexed.id, &indexed.path);
    let evidence_path = control.join("reload-evidence.jsonl");
    let evidence_deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        let records = fs::read_to_string(&evidence_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect::<Vec<_>>();
        if records.iter().any(|record| {
            record["generation"] == generation
                && record["sequence"]
                    .as_u64()
                    .is_some_and(|sequence| sequence > 0)
                && record["kind"] == "event/fileIndexed"
                && record["path_hash"] == hashed_path(event_path)
        }) {
            break;
        }
        assert!(
            Instant::now() < evidence_deadline,
            "real host route did not publish structural event ownership: {records:?}; artifacts: {:?}",
            read_all_artifacts(&control)
        );
        thread::yield_now();
    }

    drop(prepared);
    drop(owner);
}

#[test]
fn cooperative_reload_fixture_exposes_causal_controls_without_leaking_content() {
    let host_control = TempDir::new().expect("create isolated real-host reload controls");
    let host_status = Command::new(std::env::current_exe().expect("current integration test"))
        .args([
            "--ignored",
            "--exact",
            "cooperative_reload_fixture_host_boundary_process_helper",
            "--nocapture",
        ])
        .env("TOWER_TEST_HELPER_CONTROL_DIR", host_control.path())
        .env("RUST_TEST_THREADS", "1")
        .status()
        .expect("run isolated real-host reload fixture proof");
    assert!(
        host_status.success(),
        "real-host fixture proof failed: {host_status}"
    );

    let control = TempDir::new().expect("create isolated reload fixture controls");

    check_fixture_gates(control.path());
    check_contract_changes(control.path());
    check_initialize_failures(control.path());
    check_mutation_and_restart(control.path());
    check_late_response(control.path());
    check_evidence_failures(control.path());
    check_fixture_artifacts(control.path());
}

fn check_fixture_gates(control: &Path) {
    let mut environment = FixtureProcess::spawn_from_environment(
        control,
        "environment",
        "normal",
        "initialize",
        "environment-only-label",
    );
    environment.send(initialize(1));
    wait_for_path(&scoped(control, "environment", "initialize_entered"));
    environment.assert_no_frame();
    release(control, "environment", "initialize_release");
    initialized_data(&environment.recv());
    environment.send(invoke_echo(2, json!({})));
    let environment_response = environment.recv();
    assert_eq!(
        environment_response["result"]["data"]["build_label"],
        "environment-only-label"
    );
    environment.shutdown(3);

    run_gated_phase(
        control,
        "gateinitialize",
        "initialize",
        "initialize_entered",
        "initialize_release",
    );
    run_gated_phase(
        control,
        "gateinvoke",
        "invokeTool",
        "invoke_tool_entered",
        "invoke_tool_release",
    );
    run_gated_phase(
        control,
        "gateevent",
        "deliverEvent",
        "deliver_event_entered",
        "deliver_event_release",
    );
}

fn check_contract_changes(control: &Path) {
    let mut normal = FixtureProcess::spawn(control, "normal", "normal", None, "candidate-label");
    assert_pid_marker(control, "normal", normal.id());
    let baseline = initialized_data(&initialize_normally(&mut normal, 1)).clone();
    assert_normal_init_shape(&baseline);
    normal.shutdown(2);

    enum ContractChange {
        Capability,
        Event,
        Description,
        Schema,
        MalformedSchema,
        Tool,
    }

    let init_matrix = [
        (
            "capability",
            "capability_change",
            ContractChange::Capability,
        ),
        ("event", "event_change", ContractChange::Event),
        (
            "description",
            "description_change",
            ContractChange::Description,
        ),
        ("schema", "schema_change", ContractChange::Schema),
        (
            "malformedschema",
            "malformed_schema",
            ContractChange::MalformedSchema,
        ),
        ("tool", "tool_change", ContractChange::Tool),
    ];
    for (control_id, scenario, change) in init_matrix {
        let mut process =
            FixtureProcess::spawn(control, control_id, scenario, None, "candidate-label");
        assert_pid_marker(control, control_id, process.id());
        let response = initialize_normally(&mut process, 1);
        let data = initialized_data(&response);
        match change {
            ContractChange::Capability => assert_only_capability_changed(&baseline, data),
            ContractChange::Event => assert_only_event_changed(&baseline, data),
            ContractChange::Description => assert_only_echo_description_changed(&baseline, data),
            ContractChange::Schema => assert_only_echo_field_changed(
                &baseline,
                data,
                "schema_json",
                r#"{"type":"object"}"#,
            ),
            ContractChange::MalformedSchema => {
                assert_only_echo_field_changed(&baseline, data, "schema_json", "{")
            }
            ContractChange::Tool => assert_only_echo_is_removed(&baseline, data),
        }
        process.shutdown(2);
    }
}

fn check_initialize_failures(control: &Path) {
    for (control_id, scenario) in [
        ("crashinit", "crash_on_initialize"),
        ("initerror", "initialize_error"),
    ] {
        let mut process = FixtureProcess::spawn(
            control,
            control_id,
            scenario,
            Some("initialize"),
            "failure-label",
        );
        process.send(initialize(1));
        wait_for_path(&scoped(control, control_id, "initialize_entered"));
        process.assert_no_frame();
        assert!(
            !scoped(control, control_id, "crash_triggered").exists(),
            "crash must wait for initialize release"
        );
        release(control, control_id, "initialize_release");
        if scenario == "crash_on_initialize" {
            process.assert_no_frame();
            wait_for_path(&scoped(control, control_id, "crash_triggered"));
            assert!(!process.wait_for_exit().success());
        } else {
            let response = process.recv();
            assert_eq!(response["id"], 1);
            assert_eq!(response["error"]["code"], -32000);
            assert!(
                response["error"]["message"]
                    .as_str()
                    .is_some_and(|message| !message.is_empty()),
                "initialize failure must have a protocol error message: {response}"
            );
            process.shutdown(2);
        }
    }

    let mut hanging = FixtureProcess::spawn(
        control,
        "inithang",
        "initialize_hang",
        Some("initialize"),
        "hang-label",
    );
    hanging.send(initialize(1));
    wait_for_path(&scoped(control, "inithang", "initialize_entered"));
    hanging.assert_no_frame();
    release(control, "inithang", "initialize_release");
    hanging.assert_no_frame();
    drop(hanging);

    let init_failure_control = TempDir::new().expect("create initialize marker failure controls");
    let mut init_marker_failure = FixtureProcess::spawn(
        init_failure_control.path(),
        "initmarkerfailure",
        "normal",
        Some("initialize"),
        "failure-label",
    );
    init_marker_failure.send(initialize(1));
    wait_for_path(&scoped(
        init_failure_control.path(),
        "initmarkerfailure",
        "initialize_entered",
    ));
    fs::create_dir(scoped(
        init_failure_control.path(),
        "initmarkerfailure",
        "initialize_completed",
    ))
    .expect("block initialize marker publication");
    release(
        init_failure_control.path(),
        "initmarkerfailure",
        "initialize_release",
    );
    initialized_data(&init_marker_failure.recv());
    init_marker_failure.assert_no_frame();
    assert!(!init_marker_failure.wait_for_exit().success());

    let mut exiting = FixtureProcess::spawn(
        control,
        "exitafterinit",
        "exit_after_initialize",
        None,
        "exit-label",
    );
    exiting.send(initialize(1));
    let response = exiting.recv();
    initialized_data(&response);
    wait_for_path(&scoped(control, "exitafterinit", "initialize_completed"));
    assert!(
        !scoped(control, "exitafterinit", "exit_after_initialize").exists(),
        "exit-after-initialize must remain live until exit_release"
    );
    exiting.assert_running();
    release(control, "exitafterinit", "exit_release");
    wait_for_path(&scoped(control, "exitafterinit", "exit_after_initialize"));
    assert!(exiting.wait_for_exit().success());
}

fn check_mutation_and_restart(control: &Path) {
    let mut mutating = FixtureProcess::spawn(
        control,
        "mutation",
        "mutation_during_initialize",
        None,
        "mutation-label",
    );
    mutating.send(initialize(1));
    let host_call = mutating.recv();
    assert!(host_call["method"].is_string(), "{host_call}");
    assert!(
        host_call["method"].as_str().unwrap().contains("apply"),
        "initialization mutation must cross the HostCall boundary: {host_call}"
    );
    wait_for_path(&scoped(control, "mutation", "mutation_attempted"));
    mutating.send(invoke_echo(
        2,
        json!({"request": REQUEST_SENTINEL, "secret": SECRET_SENTINEL}),
    ));
    mutating.send(json!({
        "jsonrpc":"2.0",
        "id":host_call["id"],
        "error":{"code":-32603, "message":"capability denied"}
    }));
    let initialized = mutating.recv();
    assert_eq!(
        initialized["id"], 1,
        "queued invoke overtook initialize: {initialized}"
    );
    let queued = mutating.recv();
    assert_eq!(queued["id"], 2, "queued request was discarded: {queued}");
    mutating.shutdown(3);

    let mut crashing = FixtureProcess::spawn(
        control,
        "crashinvoke",
        "crash_on_invoke",
        Some("invokeTool"),
        "crash-label",
    );
    initialize_normally(&mut crashing, 1);
    crashing.send(invoke_echo(2, json!({})));
    wait_for_path(&scoped(control, "crashinvoke", "invoke_tool_entered"));
    release(control, "crashinvoke", "invoke_tool_release");
    wait_for_path(&scoped(control, "crashinvoke", "crash_triggered"));
    assert!(!crashing.wait_for_exit().success());
    let mut restarted = FixtureProcess::spawn(
        control,
        "crashinvoke",
        "crash_on_invoke",
        None,
        "restart-label",
    );
    initialize_normally(&mut restarted, 1);
    restarted.send(invoke_echo(2, json!({})));
    assert_eq!(
        restarted.recv()["id"],
        2,
        "crash trigger was not consumed once"
    );
    restarted.shutdown(3);
}

fn check_late_response(control: &Path) {
    let mut late = FixtureProcess::spawn(
        control,
        ARGV_SENTINEL,
        "emit_late_response",
        None,
        "late-label",
    );
    initialize_normally(&mut late, 1);
    late.send(invoke_echo(7, json!({"request": REQUEST_SENTINEL})));
    assert_eq!(late.recv()["id"], 7);
    late.send(deliver_event(8, 17));
    assert_eq!(late.recv()["id"], 8);
    late.send(request(9, "shutdown", json!({})));
    late.assert_no_frame();
    release(control, ARGV_SENTINEL, "late_release");
    let duplicate = late.recv();
    assert_eq!(
        duplicate["id"], 7,
        "late response must retain the old request id"
    );
    assert!(!duplicate.to_string().contains(REQUEST_SENTINEL));
    assert!(!duplicate.to_string().contains(PATH_SENTINEL));
    let shutdown = late.recv();
    assert_eq!(shutdown["id"], 9);
    assert!(late.wait_for_exit().success());
}

fn check_evidence_failures(control: &Path) {
    let evidence_failure_control = TempDir::new().expect("create evidence failure controls");
    let mut event_evidence_failure = FixtureProcess::spawn(
        evidence_failure_control.path(),
        "eventevidencefailure",
        "normal",
        None,
        "failure-label",
    );
    initialize_normally(&mut event_evidence_failure, 1);
    fs::create_dir(
        evidence_failure_control
            .path()
            .join("reload-evidence.jsonl"),
    )
    .expect("block event evidence append");
    event_evidence_failure.send(deliver_event(2, 1));
    let event_error = event_evidence_failure.recv();
    assert_eq!(event_error["error"]["code"], -32602, "{event_error}");
    event_evidence_failure.shutdown(3);

    let late_failure_control = TempDir::new().expect("create late evidence failure controls");
    let mut late_evidence_failure = FixtureProcess::spawn(
        late_failure_control.path(),
        "lateevidencefailure",
        "emit_late_response",
        None,
        "failure-label",
    );
    initialize_normally(&mut late_evidence_failure, 1);
    late_evidence_failure.send(invoke_echo(7, json!({})));
    assert_eq!(late_evidence_failure.recv()["id"], 7);
    fs::create_dir(late_failure_control.path().join("reload-evidence.jsonl"))
        .expect("block late evidence append");
    late_evidence_failure.send(request(9, "shutdown", json!({})));
    release(
        late_failure_control.path(),
        "lateevidencefailure",
        "late_release",
    );
    late_evidence_failure.assert_no_frame();
    assert!(!late_evidence_failure.wait_for_exit().success());

    let invalid_scope = control.join("invalid-id");
    let mut invalid = FixtureProcess::spawn(control, "invalid-id", "normal", None, "invalid-label");
    assert!(!invalid.wait_for_exit().success());
    assert!(!invalid_scope.exists(), "invalid control id created files");

    let legacy_control = TempDir::new().expect("create isolated unscoped fixture controls");
    let mut legacy = FixtureProcess::spawn_unscoped(legacy_control.path());
    initialize_normally(&mut legacy, 1);
    legacy.send(deliver_event(2, 23));
    assert_eq!(legacy.recv().pointer("/result/type"), Some(&json!("Ack")));
    legacy.shutdown(3);
    let legacy_artifacts = read_all_artifacts(legacy_control.path());
    let legacy_records = structural_records(&legacy_artifacts)
        .into_iter()
        .filter(|record| record.get("path_hash").is_some())
        .collect::<Vec<_>>();
    assert_eq!(
        legacy_records,
        vec![json!({
            "generation": 41,
            "sequence": 23,
            "kind": "event/fileChanged",
            "path_hash": hashed_path(PATH_SENTINEL),
        })],
        "unscoped controls must retain only structural event evidence"
    );
    assert!(
        !legacy_artifacts
            .iter()
            .any(|(_, content)| content.contains(PATH_SENTINEL)),
        "unscoped event evidence leaked the raw path"
    );
}

fn check_fixture_artifacts(control: &Path) {
    let artifacts = read_all_artifacts(control);
    let evidence = structural_records(&artifacts);
    let event_keys = BTreeSet::from([
        "generation".to_owned(),
        "kind".to_owned(),
        "path_hash".to_owned(),
        "sequence".to_owned(),
    ]);
    let late_keys = BTreeSet::from([
        "completion_status".to_owned(),
        "generation".to_owned(),
        "request_id".to_owned(),
    ]);
    let event_records: Vec<Value> = evidence
        .iter()
        .filter(|record| {
            record
                .as_object()
                .map(|object| object.keys().cloned().collect::<BTreeSet<_>>() == event_keys)
                .unwrap_or(false)
        })
        .cloned()
        .collect();
    assert_eq!(
        event_records.len(),
        2,
        "expected exact structural event evidence: {evidence:?}"
    );
    let path_hash = hashed_path(PATH_SENTINEL);
    assert_eq!(
        event_records,
        vec![
            json!({
                "generation": 41,
                "sequence": 1,
                "kind": "event/fileChanged",
                "path_hash": path_hash,
            }),
            json!({
                "generation": 41,
                "sequence": 17,
                "kind": "event/fileChanged",
                "path_hash": hashed_path(PATH_SENTINEL),
            }),
        ],
        "event evidence must be the exact ordered structural tuples"
    );
    let late_records: Vec<Value> = evidence
        .iter()
        .filter(|record| {
            record
                .as_object()
                .map(|object| object.keys().cloned().collect::<BTreeSet<_>>() == late_keys)
                .unwrap_or(false)
        })
        .cloned()
        .collect();
    assert_eq!(
        late_records.len(),
        1,
        "expected one late-response evidence record"
    );
    assert_eq!(
        late_records,
        vec![json!({
            "generation": 41,
            "request_id": 7,
            "completion_status": "completed",
        })],
        "late evidence must retain only the completed request's structural ownership"
    );

    let evidence_text = artifacts
        .iter()
        .map(|(_, content)| content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    for private in [
        REQUEST_SENTINEL,
        PATH_SENTINEL,
        SECRET_SENTINEL,
        ARGV_SENTINEL,
    ] {
        assert!(
            !evidence_text.contains(private),
            "fixture evidence leaked {private:?}"
        );
    }
    for (path, content) in &artifacts {
        let marker = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if matches!(
            marker,
            "initialize_entered"
                | "initialize_completed"
                | "invoke_tool_entered"
                | "deliver_event_entered"
                | "mutation_attempted"
                | "candidate_pid"
                | "crash_triggered"
                | "exit_after_initialize"
        ) {
            assert_marker_value_shape(path, content);
        }
    }
}

#[test]
fn reloads_one_extension_while_two_clients_remain_connected() {
    use reload::{CandidateScenario, ReloadMilestone, ReloadProcessHarness};

    let sidecar_count = std::env::var("TOWER_RELOAD_SIDECARS")
        .map(|value| {
            value
                .parse::<usize>()
                .expect("TOWER_RELOAD_SIDECARS must be a positive integer")
        })
        .unwrap_or(1);
    assert!(sidecar_count > 0, "at least one sidecar is required");

    let mut harness = ReloadProcessHarness::start_gated(sidecar_count);
    let owner_pids = harness.owner_process_ids();
    assert_eq!(owner_pids.len(), sidecar_count);
    assert_eq!(
        owner_pids.iter().copied().collect::<BTreeSet<_>>().len(),
        sidecar_count,
        "every configured extension must have an independently supervised process"
    );

    let extension = harness.extension_name(0);
    let tool = harness.tool_name(0);
    let old_label = harness.active_label(0);
    harness.gate_active_calls(&extension);
    harness.prepare_candidate(&extension, CandidateScenario::Normal, &[]);

    let mut first_client = harness.first_client();
    let mut second_client = harness.second_client();
    let old_call = first_client.call_async(&tool, json!({"call": "old-generation"}));
    harness.wait_for(ReloadMilestone::ActiveCallEntered);

    let reload_call =
        second_client.call_async("tower_extension_reload", json!({"extension": extension}));
    harness.wait_for(ReloadMilestone::AdmissionPaused);
    let queued_call = first_client.call_async(&tool, json!({"call": "queued-during-drain"}));

    harness.release(&harness.extension_name(0), "invoke_tool_release");
    let old_response = old_call.wait().response;
    assert_eq!(old_response["build_label"], old_label);
    assert_eq!(old_response["completion_ordinal"], 1);

    harness.wait_for(ReloadMilestone::AdmissionResumed);
    let reload_response = reload_call.wait().response;
    assert_eq!(reload_response["outcome"], "activated");
    assert_eq!(reload_response["extension"], harness.extension_name(0));
    assert_eq!(reload_response["reason"], Value::Null);
    assert_eq!(reload_response["restart_required"], false);
    assert_ne!(
        reload_response["active_build"],
        reload_response["previous_build"]
    );
    assert_ne!(
        reload_response["active_generation"],
        reload_response["previous_generation"]
    );

    let new_response = queued_call.wait().response;
    assert_ne!(new_response["build_label"], old_label);
    assert_eq!(new_response["completion_ordinal"], 1);

    for index in 1..sidecar_count {
        let response = first_client
            .call(&harness.tool_name(index), json!({"probe": index}))
            .response;
        assert_eq!(response["build_label"], harness.active_label(index));
    }
    assert!(
        first_client
            .call(&tool, json!({"probe": "first-client"}))
            .response["build_label"]
            .is_string()
    );
    assert!(
        second_client
            .call(&tool, json!({"probe": "second-client"}))
            .response["build_label"]
            .is_string()
    );

    harness.shutdown_and_assert_all_owners_reaped();
}

#[test]
fn rejected_candidates_keep_active_extension_usable() {
    use reload::{CandidateScenario, ReloadProcessHarness};

    #[derive(Clone, Copy)]
    struct Case {
        scenario: CandidateScenario,
        reason: &'static str,
        field: Option<&'static str>,
        candidate_launched: bool,
    }

    let cases = [
        Case {
            scenario: CandidateScenario::CrashOnInitialize,
            reason: "candidate_crashed",
            field: None,
            candidate_launched: true,
        },
        Case {
            scenario: CandidateScenario::InitializeHang,
            reason: "candidate_initialize_timed_out",
            field: None,
            candidate_launched: true,
        },
        Case {
            scenario: CandidateScenario::InitializeError,
            reason: "candidate_initialize_failed",
            field: None,
            candidate_launched: true,
        },
        Case {
            scenario: CandidateScenario::ExitAfterInitialize,
            reason: "candidate_exited",
            field: None,
            candidate_launched: true,
        },
        Case {
            scenario: CandidateScenario::CapabilityChange,
            reason: "contract_mismatch",
            field: Some("capabilities"),
            candidate_launched: true,
        },
        Case {
            scenario: CandidateScenario::EventChange,
            reason: "contract_mismatch",
            field: Some("events"),
            candidate_launched: true,
        },
        Case {
            scenario: CandidateScenario::DescriptionChange,
            reason: "contract_mismatch",
            field: Some("tool_description"),
            candidate_launched: true,
        },
        Case {
            scenario: CandidateScenario::SchemaChange,
            reason: "contract_mismatch",
            field: Some("tool_schema"),
            candidate_launched: true,
        },
        Case {
            scenario: CandidateScenario::MalformedSchema,
            reason: "contract_mismatch",
            field: Some("tool_schema"),
            candidate_launched: true,
        },
        Case {
            scenario: CandidateScenario::ToolChange,
            reason: "contract_mismatch",
            field: Some("tool_set"),
            candidate_launched: true,
        },
        Case {
            scenario: CandidateScenario::ManifestIdentityChange,
            reason: "contract_mismatch",
            field: Some("identity"),
            candidate_launched: false,
        },
        Case {
            scenario: CandidateScenario::ManifestReloadPolicyChange,
            reason: "contract_mismatch",
            field: Some("reload_policy"),
            candidate_launched: true,
        },
        Case {
            scenario: CandidateScenario::ManifestPermissionsChange,
            reason: "contract_mismatch",
            field: Some("permissions"),
            candidate_launched: true,
        },
        Case {
            scenario: CandidateScenario::UnsupportedActiveManifest,
            reason: "unsupported",
            field: None,
            candidate_launched: false,
        },
        Case {
            scenario: CandidateScenario::StateOwnedTarget,
            reason: "state_owned",
            field: None,
            candidate_launched: false,
        },
        Case {
            scenario: CandidateScenario::MutationDuringInitialize,
            reason: "mutation_denied",
            field: None,
            candidate_launched: true,
        },
    ];
    let private_values = [
        REQUEST_SENTINEL,
        PATH_SENTINEL,
        SECRET_SENTINEL,
        ARGV_SENTINEL,
    ];

    for case in cases {
        let mut harness = if case.scenario == CandidateScenario::UnsupportedActiveManifest {
            ReloadProcessHarness::start_for_scenario(1, case.scenario)
        } else {
            ReloadProcessHarness::start(1)
        };
        let extension = harness.extension_name(0);
        let tool = harness.tool_name(0);
        let active_label = harness.active_label(0);
        let before = harness.active_state(&extension);
        let mut client = harness.first_client();
        assert_eq!(
            client
                .call(
                    &tool,
                    json!({
                        "request":REQUEST_SENTINEL,
                        "path":PATH_SENTINEL,
                        "secret":SECRET_SENTINEL,
                        "argv":ARGV_SENTINEL,
                    }),
                )
                .response["build_label"],
            active_label,
            "precondition failed for {}",
            case.reason
        );

        harness.prepare_candidate(&extension, case.scenario, &private_values);
        let response = client
            .call("tower_extension_reload", json!({"extension": extension}))
            .response;
        assert_eq!(
            response,
            json!({
                "outcome": "rejected",
                "extension": harness.extension_name(0),
                "active_build": before.build,
                "previous_build": null,
                "active_generation": before.generation,
                "previous_generation": null,
                "reason": {"code": case.reason, "field": case.field},
                "restart_required": case.field.is_some(),
            }),
            "scenario {:?}",
            case.scenario
        );
        assert_eq!(harness.active_state(&extension), before);
        assert_eq!(
            client.call(&tool, json!({"probe": "after"})).response["build_label"],
            active_label,
            "active route changed for {:?}",
            case.scenario
        );

        let candidate_pids = harness.candidate_process_ids();
        let descendant_pids = harness.candidate_descendant_process_ids();
        assert_eq!(
            !candidate_pids.is_empty(),
            case.candidate_launched,
            "unexpected candidate launch behavior for {:?}",
            case.scenario
        );
        assert_eq!(
            !descendant_pids.is_empty(),
            case.candidate_launched,
            "unexpected candidate descendant launch behavior for {:?}",
            case.scenario
        );
        for pid in candidate_pids.into_iter().chain(descendant_pids) {
            harness.assert_process_reaped(pid);
        }

        let captured = harness
            .artifacts()
            .into_iter()
            .map(|artifact| format!("{}\n{}", artifact.path.display(), artifact.content))
            .chain(std::iter::once(harness.captured_logs()))
            .chain(std::iter::once(response.to_string()))
            .collect::<Vec<_>>()
            .join("\n");
        for private in private_values {
            assert!(
                !captured.contains(private),
                "private sentinel leaked for {:?}",
                case.scenario
            );
        }

        harness.shutdown_and_assert_all_owners_reaped();
    }
}

#[test]
fn concurrent_reload_requests_start_one_candidate() {
    use reload::{CandidateScenario, ReloadMilestone, ReloadProcessHarness};

    let mut harness = ReloadProcessHarness::start(1);
    let extension = harness.extension_name(0);
    let tool = harness.tool_name(0);
    let before = harness.active_state(&extension);
    harness.prepare_candidate_with_gate(&extension, CandidateScenario::Normal, "initialize", &[]);

    let first_reload = harness
        .first_client()
        .call_async("tower_extension_reload", json!({"extension": extension}));
    harness.wait_for(ReloadMilestone::CandidateInitializeEntered);

    let second_reload = harness
        .second_client()
        .call("tower_extension_reload", json!({"extension": extension}))
        .response;
    assert_eq!(
        second_reload,
        json!({
            "outcome": "rejected",
            "extension": extension,
            "active_build": before.build,
            "previous_build": null,
            "active_generation": before.generation,
            "previous_generation": null,
            "reason": {"code": "concurrent_reload", "field": null},
            "restart_required": false,
        })
    );
    assert_eq!(harness.candidate_process_ids().len(), 1);
    assert_eq!(harness.candidate_descendant_process_ids().len(), 1);

    harness.release_candidate("initialize_release");
    let activated = first_reload.wait().response;
    assert_eq!(activated["outcome"], "activated");
    assert_eq!(
        harness
            .first_client()
            .call(&tool, json!({"probe": "after-concurrent-reload"}))
            .response["build_label"],
        "candidate"
    );
    for pid in harness.owner_process_ids() {
        harness.assert_process_reaped(pid);
    }

    harness.shutdown_and_assert_all_owners_reaped();
}

#[test]
fn reload_rejects_unknown_and_quarantined_targets() {
    use reload::{CandidateScenario, ReloadProcessHarness};

    let harness = ReloadProcessHarness::start_for_scenario(1, CandidateScenario::CrashOnInvoke);
    let extension = harness.extension_name(0);
    let tool = harness.tool_name(0);
    let before = harness.active_state(&extension);

    let unknown = harness
        .first_client()
        .call(
            "tower_extension_reload",
            json!({"extension": "unknown_reload_target"}),
        )
        .response;
    assert_eq!(
        unknown,
        json!({
            "outcome": "rejected",
            "extension": "unknown_reload_target",
            "active_build": null,
            "previous_build": null,
            "active_generation": null,
            "previous_generation": null,
            "reason": {"code": "unknown_extension", "field": null},
            "restart_required": false,
        })
    );

    for attempt in 0..3 {
        harness.arm_active_crash(&extension);
        let response = harness
            .first_client()
            .call_async(&tool, json!({"attempt": attempt}))
            .wait_raw_once();
        assert!(
            response.get("error").is_some()
                || response.pointer("/result/isError") == Some(&json!(true)),
            "quarantine strike did not complete as an error: {response}"
        );
    }

    let quarantined = harness
        .second_client()
        .call("tower_extension_reload", json!({"extension": extension}))
        .response;
    assert_eq!(quarantined["outcome"], "rejected");
    assert_eq!(quarantined["extension"], extension);
    assert_eq!(quarantined["active_build"], before.build);
    assert!(quarantined["active_generation"].is_string());
    assert_eq!(quarantined["previous_build"], Value::Null);
    assert_eq!(quarantined["previous_generation"], Value::Null);
    assert_eq!(
        quarantined["reason"],
        json!({"code": "quarantined", "field": null})
    );
    assert_eq!(quarantined["restart_required"], false);
    assert!(harness.candidate_process_ids().is_empty());

    harness.shutdown_and_assert_all_owners_reaped();
}

#[test]
fn reload_aborts_when_active_calls_cannot_drain() {
    use reload::{CandidateScenario, ReloadMilestone, ReloadProcessHarness};

    let drain_timeout = Duration::from_millis(250);
    let mut harness = ReloadProcessHarness::start_with_drain_timeout(1, drain_timeout);
    let extension = harness.extension_name(0);
    let tool = harness.tool_name(0);
    let active_label = harness.active_label(0);
    let before = harness.active_state(&extension);
    harness.gate_active_calls(&extension);
    harness.prepare_candidate(&extension, CandidateScenario::Normal, &[]);

    let first_client = harness.first_client();
    let second_client = harness.second_client();
    let old_call = first_client.call_async(&tool, json!({"call": "cannot-drain"}));
    harness.wait_for(ReloadMilestone::ActiveCallEntered);
    let reload_call =
        second_client.call_async("tower_extension_reload", json!({"extension": extension}));
    harness.wait_for(ReloadMilestone::AdmissionPaused);
    let queued_call = first_client.call_async(&tool, json!({"call": "queued"}));

    let response = reload_call.wait().response;
    assert_eq!(
        response,
        json!({
            "outcome": "aborted",
            "extension": harness.extension_name(0),
            "active_build": before.build,
            "previous_build": null,
            "active_generation": before.generation,
            "previous_generation": null,
            "reason": {"code": "drain_deadline_exceeded", "field": null},
            "restart_required": false,
        })
    );
    harness.wait_for(ReloadMilestone::AdmissionResumed);
    assert!(
        harness.admission_pause_duration() <= drain_timeout + Duration::from_secs(1),
        "admission remained paused beyond the configured drain bound"
    );
    assert_eq!(harness.active_state(&extension), before);
    assert_eq!(harness.candidate_invocation_count(), 0, "call was replayed");

    harness.release(&extension, "invoke_tool_release");
    let old_response = old_call.wait().response;
    let queued_response = queued_call.wait().response;
    assert_eq!(old_response["build_label"], active_label);
    assert_eq!(old_response["completion_ordinal"], 1);
    assert_eq!(queued_response["build_label"], active_label);
    assert_eq!(queued_response["completion_ordinal"], 2);

    let candidate_pids = harness.candidate_process_ids();
    let descendant_pids = harness.candidate_descendant_process_ids();
    assert!(
        !candidate_pids.is_empty(),
        "drain candidate was not launched"
    );
    assert!(
        !descendant_pids.is_empty(),
        "drain candidate descendant was not launched"
    );
    for pid in candidate_pids.into_iter().chain(descendant_pids) {
        harness.assert_process_reaped(pid);
    }
    harness.shutdown_and_assert_all_owners_reaped();
}

#[test]
fn activation_fence_delivers_buffered_events_once() {
    use reload::{CandidateScenario, ReloadMilestone, ReloadProcessHarness};

    let mut harness =
        ReloadProcessHarness::start_gated_with_initialize_timeout(Duration::from_secs(5));
    let extension = harness.extension_name(0);
    let tool = harness.tool_name(0);
    let before = harness.active_state(&extension);
    let retired_pid = harness.active_process_id(&extension);
    let retired_descendant = harness.active_descendant_process_id(&extension);
    let mut mutation_client = harness.first_client();
    mutation_client.call(
        "tower_create_file",
        json!({"path":"snapshot.rs", "content":"fn snapshot() {}\n"}),
    );

    harness.gate_active_calls(&extension);
    harness.prepare_candidate_with_gate(&extension, CandidateScenario::Normal, "initialize", &[]);
    let reload_call = harness
        .second_client()
        .call_async("tower_extension_reload", json!({"extension": extension}));
    harness.wait_for(ReloadMilestone::CandidateInitializeEntered);
    harness.write_workspace_file("during-initialize.rs", "fn during_initialize() {}\n");
    wait_for_indexed_path(&mut mutation_client, "during-initialize.rs");
    let old_call = mutation_client.call_async(&tool, json!({"call":"hold-drain"}));
    harness.wait_for(ReloadMilestone::ActiveCallEntered);
    harness.release_candidate("initialize_release");
    harness.wait_for(ReloadMilestone::AdmissionPaused);
    let mut mutation_client = harness.first_client();
    harness.write_workspace_file("during-drain.rs", "fn during_drain() {}\n");
    wait_for_indexed_path(&mut mutation_client, "during-drain.rs");
    harness.release(&extension, "invoke_tool_release");
    let old_response = old_call.wait().response;
    assert_eq!(old_response["build_label"], harness.active_label(0));
    assert_eq!(old_response["completion_ordinal"], 1);

    let activated = reload_call.wait().response;
    assert_eq!(activated["outcome"], "activated");
    assert_eq!(activated["reason"], Value::Null);
    assert_eq!(activated["previous_build"], before.build);
    assert_eq!(activated["previous_generation"], before.generation);
    harness.wait_for(ReloadMilestone::AdmissionResumed);
    harness.write_workspace_file("after-activation.rs", "fn after_activation() {}\n");
    wait_for_indexed_path(&mut mutation_client, "after-activation.rs");

    // This only establishes that the expected stream has begun.  The following
    // public delivery barrier closes the stream before its cardinality is checked.
    wait_for_event_records(&harness, generation_from_response(&activated), 4);

    // `call_tool` places a delivery-worker barrier before invocation.  Because the
    // indexed post-activation event was committed before this request, its ACK is a
    // causal end marker for the complete event stream we inspect below.
    let delivery_barrier = mutation_client
        .call(
            &tool,
            json!({"probe":"post-activation-event-delivery-barrier"}),
        )
        .response;
    assert_eq!(delivery_barrier["build_label"], "candidate");

    let generation = generation_from_response(&activated);
    let records = event_records_for_generation(&harness, generation);
    assert_eq!(
        records,
        vec![
            structural_event(generation, 1, "event/fileIndexed", "snapshot.rs"),
            structural_event(generation, 2, "event/fileChanged", "during-initialize.rs",),
            structural_event(generation, 3, "event/fileChanged", "during-drain.rs"),
            structural_event(generation, 4, "event/fileChanged", "after-activation.rs",),
        ],
        "snapshot and post-cut events must be delivered once in source order"
    );
    harness.assert_process_reaped(retired_pid);
    harness.assert_process_reaped(retired_descendant);

    harness.shutdown_and_assert_all_owners_reaped();

    let mut overflow = ReloadProcessHarness::start_with_event_buffer_capacity(2);
    let extension = overflow.extension_name(0);
    let before = overflow.active_state(&extension);
    let active_generation = before
        .generation
        .parse::<u64>()
        .expect("numeric active generation");
    let active_records_before = event_records_for_generation(&overflow, active_generation);
    let first_active_sequence = active_records_before.last().map_or(1, |record| {
        record["sequence"].as_u64().expect("event sequence") + 1
    });
    overflow.prepare_candidate_with_gate(&extension, CandidateScenario::Normal, "initialize", &[]);
    let reload_call = overflow
        .first_client()
        .call_async("tower_extension_reload", json!({"extension": extension}));
    overflow.wait_for(ReloadMilestone::CandidateInitializeEntered);
    let mut client = overflow.second_client();
    for index in 0..3 {
        let path = format!("overflow-{index}.rs");
        overflow.write_workspace_file(&path, &format!("fn overflow_{index}() {{}}\n"));
        wait_for_indexed_path(&mut client, &path);
    }
    overflow.release_candidate("initialize_release");
    let aborted = reload_call.wait().response;
    assert_eq!(
        aborted,
        json!({
            "outcome":"aborted",
            "extension":overflow.extension_name(0),
            "active_build":before.build,
            "previous_build":null,
            "active_generation":before.generation,
            "previous_generation":null,
            "reason":{"code":"event_buffer_overflow", "field":null},
            "restart_required":false,
        })
    );
    let active = client
        .call(&overflow.tool_name(0), json!({"probe":"after-overflow"}))
        .response;
    assert_eq!(active["build_label"], overflow.active_label(0));
    assert_eq!(active["completion_ordinal"], 1);
    let active_records_after = event_records_for_generation(&overflow, active_generation);
    assert_eq!(
        &active_records_after[active_records_before.len()..],
        &[
            structural_event(
                active_generation,
                first_active_sequence,
                "event/fileChanged",
                "overflow-0.rs",
            ),
            structural_event(
                active_generation,
                first_active_sequence + 1,
                "event/fileChanged",
                "overflow-1.rs",
            ),
            structural_event(
                active_generation,
                first_active_sequence + 2,
                "event/fileChanged",
                "overflow-2.rs",
            ),
        ],
        "overflow abort must preserve exact active-generation delivery"
    );
    for pid in overflow
        .candidate_process_ids()
        .into_iter()
        .chain(overflow.candidate_descendant_process_ids())
    {
        overflow.assert_process_reaped(pid);
    }
    overflow.shutdown_and_assert_all_owners_reaped();
}

#[test]
fn late_messages_from_retired_process_are_ignored() {
    use reload::{CandidateScenario, ReloadMilestone, ReloadProcessHarness};

    let mut harness =
        ReloadProcessHarness::start_for_scenario(1, CandidateScenario::EmitLateResponse);
    let extension = harness.extension_name(0);
    let tool = harness.tool_name(0);
    let before = harness.active_state(&extension);
    let retired_pid = harness.active_process_id(&extension);
    let retired_descendant = harness.active_descendant_process_id(&extension);
    let old_generation = before
        .generation
        .parse::<u64>()
        .expect("numeric initial generation");
    let mut first = harness.first_client();
    harness.write_workspace_file("retired-owner.rs", "fn retired_owner() {}\n");
    wait_for_indexed_path(&mut first, "retired-owner.rs");
    let old = first
        .call(&tool, json!({"request":"establish-old-id"}))
        .response;
    assert_eq!(old["build_label"], harness.active_label(0));
    assert_eq!(old["completion_ordinal"], 1);

    harness.prepare_candidate(&extension, CandidateScenario::Normal, &[]);
    let reload_call = harness
        .second_client()
        .call_async("tower_extension_reload", json!({"extension": extension}));
    harness.wait_for(ReloadMilestone::AdmissionResumed);
    let replacement_call = first.call_async(&tool, json!({"request":"replacement-owned"}));
    harness.release(&extension, "late_release");

    let replacement = replacement_call.wait_retaining_completion();
    let replacement_response = &replacement.call.response;
    assert_eq!(replacement_response["build_label"], "candidate");
    assert_eq!(replacement_response["completion_ordinal"], 1);
    let activated = reload_call.wait().response;
    assert_eq!(activated["outcome"], "activated");
    assert_eq!(activated["reason"], Value::Null);
    assert_eq!(activated["previous_build"], before.build);
    assert_eq!(activated["previous_generation"], before.generation);
    harness.assert_process_reaped(retired_pid);
    harness.assert_process_reaped(retired_descendant);
    replacement.assert_no_additional_completion();

    let late_records = structural_records_from_harness(&harness)
        .into_iter()
        .filter(|record| record.get("completion_status").is_some())
        .collect::<Vec<_>>();
    assert_eq!(
        late_records.len(),
        1,
        "late completion evidence: {late_records:?}"
    );
    assert_eq!(
        late_records[0]
            .as_object()
            .expect("late evidence object")
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "completion_status".to_owned(),
            "generation".to_owned(),
            "request_id".to_owned(),
        ])
    );
    assert_eq!(late_records[0]["generation"], old_generation);
    assert_eq!(late_records[0]["completion_status"], "completed");
    assert!(late_records[0]["request_id"].as_u64().is_some());

    harness.prepare_candidate(&extension, CandidateScenario::CapabilityChange, &[]);
    let rejected = first
        .call("tower_extension_reload", json!({"extension": extension}))
        .response;
    assert_eq!(rejected["outcome"], "rejected");
    assert_eq!(
        rejected["reason"],
        json!({"code":"contract_mismatch", "field":"capabilities"})
    );
    assert_eq!(rejected["active_build"], activated["active_build"]);
    assert_eq!(
        rejected["active_generation"],
        activated["active_generation"]
    );
    assert_eq!(
        first
            .call(&tool, json!({"probe":"after-late-frame"}))
            .response["build_label"],
        "candidate"
    );
    // Candidate 0 is the active replacement. Candidate 1 is the rejected
    // generation and must disappear, including its descendant, before the owner
    // daemon is shut down.
    harness.assert_process_reaped(harness.candidate_process_id(1));
    harness.assert_process_reaped(harness.candidate_descendant_process_id(1));
    harness.shutdown_and_assert_all_owners_reaped();
}

#[test]
fn generation_failures_preserve_single_completion_and_committed_routing() {
    use reload::{CandidateScenario, ReloadMilestone, ReloadProcessHarness};

    #[derive(Clone, Copy)]
    enum FailureCase {
        ActiveCrashDuringInitialization,
        ActiveCrashDuringDrain,
        ReplacementCrashAfterActivation,
    }

    let cases = [
        FailureCase::ActiveCrashDuringInitialization,
        FailureCase::ActiveCrashDuringDrain,
        FailureCase::ReplacementCrashAfterActivation,
    ];

    for case in cases {
        match case {
            FailureCase::ActiveCrashDuringInitialization => {
                let mut harness = ReloadProcessHarness::start(1);
                let extension = harness.extension_name(0);
                let tool = harness.tool_name(0);
                let before = harness.active_state(&extension);
                let retired_pid = harness.active_process_id(&extension);
                let retired_descendant = harness.active_descendant_process_id(&extension);
                harness.prepare_candidate_with_gate(
                    &extension,
                    CandidateScenario::Normal,
                    "initialize",
                    &[],
                );
                let reload_call = harness
                    .first_client()
                    .call_async("tower_extension_reload", json!({"extension": extension}));
                harness.wait_for(ReloadMilestone::CandidateInitializeEntered);
                kill_process(retired_pid);
                let crash_completion = harness
                    .second_client()
                    .call_async(
                        &tool,
                        json!({"case":"observe-active-crash-during-initialize"}),
                    )
                    .wait_raw_once();
                assert!(
                    crash_completion.get("error").is_some()
                        || crash_completion.pointer("/result/isError") == Some(&json!(true)),
                    "crashed active call did not complete as an error: {crash_completion}"
                );
                let routed = harness
                    .second_client()
                    .call(&tool, json!({"case":"active-crash-during-initialize"}))
                    .response;
                let restarted_pid =
                    wait_for_active_process_change(&harness, &extension, retired_pid);
                harness.assert_process_reaped(retired_pid);
                harness.assert_process_reaped(retired_descendant);
                assert_eq!(routed["build_label"], harness.active_label(0));
                assert_eq!(routed["completion_ordinal"], 1);
                harness.release_candidate("initialize_release");
                let aborted = reload_call.wait().response;
                assert_eq!(aborted["outcome"], "aborted");
                assert_eq!(
                    aborted["reason"],
                    json!({"code":"active_generation_changed", "field":null})
                );
                assert_eq!(aborted["active_build"], before.build);
                assert_eq!(aborted["active_generation"], before.generation);
                assert_ne!(restarted_pid, retired_pid);
                assert_candidate_tree_reaped(&harness);
                harness.shutdown_and_assert_all_owners_reaped();
            }
            FailureCase::ActiveCrashDuringDrain => {
                let mut harness = ReloadProcessHarness::start_gated(1);
                let extension = harness.extension_name(0);
                let tool = harness.tool_name(0);
                let retired_pid = harness.active_process_id(&extension);
                let retired_descendant = harness.active_descendant_process_id(&extension);
                harness.gate_active_calls(&extension);
                let old_call = harness
                    .first_client()
                    .call_async(&tool, json!({"case":"active-crash-during-drain"}));
                harness.wait_for(ReloadMilestone::ActiveCallEntered);
                harness.prepare_candidate(&extension, CandidateScenario::Normal, &[]);
                let reload_call = harness
                    .second_client()
                    .call_async("tower_extension_reload", json!({"extension": extension}));
                harness.wait_for(ReloadMilestone::AdmissionPaused);
                let queued = harness
                    .first_client()
                    .call_async(&tool, json!({"case":"queued-during-active-crash"}));
                kill_process(retired_pid);
                let old_completion = old_call.wait_raw_once();
                assert!(
                    old_completion.get("error").is_some()
                        || old_completion.pointer("/result/isError") == Some(&json!(true)),
                    "crashed admitted call did not complete as an error: {old_completion}"
                );
                let restarted_pid =
                    wait_for_active_process_change(&harness, &extension, retired_pid);
                harness.assert_process_reaped(retired_pid);
                harness.assert_process_reaped(retired_descendant);
                let aborted = reload_call.wait().response;
                assert_eq!(aborted["outcome"], "aborted");
                assert_eq!(
                    aborted["reason"],
                    json!({"code":"active_generation_changed", "field":null})
                );
                harness.release(&extension, "invoke_tool_release");
                let queued = queued.wait().response;
                assert_eq!(queued["build_label"], harness.active_label(0));
                assert_eq!(queued["completion_ordinal"], 1);
                assert_ne!(restarted_pid, retired_pid);
                assert_candidate_tree_reaped(&harness);
                harness.shutdown_and_assert_all_owners_reaped();
            }
            FailureCase::ReplacementCrashAfterActivation => {
                let mut harness = ReloadProcessHarness::start(1);
                let extension = harness.extension_name(0);
                let tool = harness.tool_name(0);
                harness.prepare_candidate(
                    &extension,
                    CandidateScenario::CrashOnInvoke,
                    &["request", "path", "secret", "replacement-crash"],
                );
                let activated = harness
                    .first_client()
                    .call("tower_extension_reload", json!({"extension": extension}))
                    .response;
                assert_eq!(activated["outcome"], "activated");
                assert_eq!(activated["reason"], Value::Null);
                let crashed_pid = *harness
                    .candidate_process_ids()
                    .first()
                    .expect("activated candidate pid");
                let crashed_descendant = *harness
                    .candidate_descendant_process_ids()
                    .first()
                    .expect("activated candidate descendant pid");
                let crash_completion = harness
                    .first_client()
                    .call_async(&tool, json!({"case":"replacement-crash-after-activation"}))
                    .wait_raw_once();
                assert!(
                    crash_completion.get("error").is_some()
                        || crash_completion.pointer("/result/isError") == Some(&json!(true)),
                    "crashed replacement call did not complete as an error: {crash_completion}"
                );
                harness.assert_process_reaped(crashed_pid);
                harness.assert_process_reaped(crashed_descendant);
                let mut restarted_client = harness.second_client();
                let completed = restarted_client
                    .call(&tool, json!({"case":"after-replacement-restart"}))
                    .response;
                let restarted_pid = wait_for_candidate_process_change(&harness, crashed_pid);
                let restarted_descendant = harness.candidate_descendant_process_id(0);
                assert_eq!(completed["build_label"], "replacement-crash");
                assert_eq!(completed["completion_ordinal"], 1);

                let restarted_generation = generation_from_response(&activated)
                    .checked_add(1)
                    .expect("process generation can advance");
                harness.write_workspace_file(
                    "after-replacement-restart.rs",
                    "fn after_replacement_restart() {}\n",
                );
                wait_for_indexed_path(&mut restarted_client, "after-replacement-restart.rs");
                let barrier = restarted_client
                    .call(&tool, json!({"case":"post-restart-event-barrier"}))
                    .response;
                assert_eq!(barrier["build_label"], "replacement-crash");
                wait_for_event_records(&harness, restarted_generation, 1);
                assert_eq!(
                    event_records_for_generation(&harness, restarted_generation),
                    vec![structural_event(
                        restarted_generation,
                        1,
                        "event/fileChanged",
                        "after-replacement-restart.rs",
                    )],
                    "post-restart events must follow the committed generation"
                );

                harness.prepare_candidate(&extension, CandidateScenario::Normal, &[]);
                let next = harness
                    .first_client()
                    .call("tower_extension_reload", json!({"extension": extension}))
                    .response;
                assert_eq!(next["outcome"], "activated");
                assert_eq!(next["reason"], Value::Null);
                assert_eq!(next["previous_build"], activated["active_build"]);
                assert_eq!(
                    next["previous_generation"],
                    restarted_generation.to_string()
                );
                harness.assert_process_reaped(restarted_pid);
                harness.assert_process_reaped(restarted_descendant);
                harness.shutdown_and_assert_all_owners_reaped();
            }
        }
    }
}

fn structural_event(generation: u64, sequence: u64, kind: &str, path: &str) -> Value {
    json!({
        "generation": generation,
        "sequence": sequence,
        "kind": kind,
        "path_hash": hashed_path(path),
    })
}

fn structural_records_from_harness(harness: &reload::ReloadProcessHarness) -> Vec<Value> {
    harness
        .artifacts()
        .into_iter()
        .filter(|artifact| {
            artifact.path.file_name().and_then(|name| name.to_str())
                == Some("reload-evidence.jsonl")
        })
        .flat_map(|artifact| {
            artifact
                .content
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .map(|line| serde_json::from_str(&line).expect("structural reload evidence JSON"))
        .collect()
}

fn event_records_for_generation(
    harness: &reload::ReloadProcessHarness,
    generation: u64,
) -> Vec<Value> {
    structural_records_from_harness(harness)
        .into_iter()
        .filter(|record| record["generation"] == generation && record.get("path_hash").is_some())
        .collect()
}

fn wait_for_event_records(harness: &reload::ReloadProcessHarness, generation: u64, count: usize) {
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        let records = event_records_for_generation(harness, generation);
        if records.len() >= count {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "expected {count} structural events for generation {generation}, got {records:?}; all records: {:?}; artifacts: {:?}; logs: {}",
            structural_records_from_harness(harness),
            harness.artifacts(),
            harness.captured_logs(),
        );
        thread::yield_now();
    }
}

fn generation_from_response(response: &Value) -> u64 {
    response["active_generation"]
        .as_str()
        .expect("activated generation")
        .parse::<u64>()
        .expect("numeric activated generation")
}

fn wait_for_indexed_path(client: &mut reload::ReloadMcpClient, path: &str) {
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        let response = client
            .call("tower_find_file", json!({"query":path}))
            .response;
        if response["paths"]
            .as_array()
            .is_some_and(|paths| paths.iter().any(|candidate| candidate == path))
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "watcher did not index {path}: {response}"
        );
        thread::yield_now();
    }
}

fn kill_process(pid: u32) {
    let status = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .expect("invoke kill for controlled process crash");
    assert!(status.success(), "kill failed for pid {pid}: {status}");
}

fn wait_for_active_process_change(
    harness: &reload::ReloadProcessHarness,
    extension: &str,
    previous: u32,
) -> u32 {
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        let current = harness.active_process_id(extension);
        if current != previous {
            return current;
        }
        assert!(
            Instant::now() < deadline,
            "active process did not restart; artifacts: {:?}; logs: {}",
            harness.artifacts(),
            harness.captured_logs(),
        );
        thread::yield_now();
    }
}

fn wait_for_candidate_process_change(harness: &reload::ReloadProcessHarness, previous: u32) -> u32 {
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        if let Some(current) = harness
            .candidate_process_ids()
            .into_iter()
            .find(|pid| *pid != previous)
        {
            return current;
        }
        assert!(
            Instant::now() < deadline,
            "committed candidate did not restart"
        );
        thread::yield_now();
    }
}

fn assert_candidate_tree_reaped(harness: &reload::ReloadProcessHarness) {
    let candidates = harness.candidate_process_ids();
    let descendants = harness.candidate_descendant_process_ids();
    assert!(!candidates.is_empty(), "candidate process was not observed");
    assert!(
        !descendants.is_empty(),
        "candidate descendant was not observed"
    );
    for pid in candidates.into_iter().chain(descendants) {
        harness.assert_process_reaped(pid);
    }
}

fn assert_reload_evidence_is_confidential(rendered: &str) {
    for private in [
        REQUEST_SENTINEL,
        PATH_SENTINEL,
        SECRET_SENTINEL,
        ARGV_SENTINEL,
    ] {
        assert!(
            !rendered.contains(private),
            "reload response or captured log leaked {private:?}: {rendered}"
        );
    }
}

fn assert_t008_reload_response_shape(response: &Value) {
    let object = response.as_object().expect("reload response is an object");
    let keys = object.keys().map(String::as_str).collect::<BTreeSet<_>>();
    assert_eq!(
        keys,
        BTreeSet::from([
            "outcome",
            "extension",
            "active_build",
            "previous_build",
            "active_generation",
            "previous_generation",
            "reason",
            "restart_required",
        ]),
        "reload response exposed fields outside the T008 contract: {response}"
    );
    assert!(
        matches!(
            response["outcome"].as_str(),
            Some("activated" | "rejected" | "aborted" | "reload_not_configured")
        ),
        "reload response has an invalid outcome: {response}"
    );
    assert!(
        response["extension"].is_string(),
        "reload response extension: {response}"
    );
    for field in [
        "active_build",
        "previous_build",
        "active_generation",
        "previous_generation",
    ] {
        assert!(
            response[field].is_null() || response[field].is_string(),
            "reload response {field} is not bounded metadata: {response}"
        );
    }
    assert!(
        response["reason"].is_null()
            || response["reason"].as_object().is_some_and(|reason| {
                reason.keys().map(String::as_str).collect::<BTreeSet<_>>()
                    == BTreeSet::from(["code", "field"])
            }),
        "reload response reason exposed fields outside the T008 contract: {response}"
    );
    assert!(
        response["restart_required"].is_boolean(),
        "reload response restart_required: {response}"
    );
    assert_reload_evidence_is_confidential(&response.to_string());
}

fn assert_host_reload_records_are_t008_metadata(records: &[Value]) {
    let permitted = BTreeSet::from([
        "extension_id",
        "build_id",
        "generation",
        "milestone",
        "status",
        "sequence",
    ]);
    for record in records {
        let object = record.as_object().expect("host reload record is an object");
        let keys = object.keys().map(String::as_str).collect::<BTreeSet<_>>();
        assert!(
            keys.is_subset(&permitted),
            "host reload record exposed fields outside T008 metadata: {record}"
        );
        assert!(
            !keys.is_empty(),
            "host reload record must contain metadata: {record}"
        );
        assert_reload_evidence_is_confidential(&record.to_string());
    }
}

fn host_reload_records(artifacts: &[reload::ReloadArtifact]) -> Vec<Value> {
    artifacts
        .iter()
        .filter(|artifact| {
            artifact.path.file_name().and_then(|name| name.to_str()) == Some("host_reload.jsonl")
        })
        .flat_map(|artifact| artifact.content.lines())
        .map(|line| serde_json::from_str(line).expect("host reload evidence JSON"))
        .collect()
}

fn run_reload_without_configured_bound_case(omitted: &str) {
    let control = PathBuf::from(
        std::env::var_os("TOWER_TEST_HELPER_CONTROL_DIR")
            .expect("parent supplies isolated unconfigured controls"),
    );
    let workspace = TempDir::new().expect("create isolated unconfigured workspace");
    let extension_dir = workspace.path().join(".tower/extensions/test_helper");
    fs::create_dir_all(&extension_dir).expect("create retained extension directory");
    let manifest = extension_dir.join("extension.toml");
    let helper = workspace_root().join("target/debug/test_helper_extension");
    let permissions = ["read_file", "index_get", "index_put", "log"];
    write_reload_manifest(
        &manifest,
        &helper,
        &ReloadManifestCase {
            control_id: "active",
            scenario: "normal",
            gate: "none",
            identity: "test_helper",
            reload: "stateless",
            permissions: &permissions,
        },
    );

    let bounds = [
        ("operation_timeout_secs", "10"),
        ("initialize_timeout_secs", "5"),
        ("drain_timeout_secs", "5"),
        ("event_buffer_capacity", "32"),
    ];
    let mut config_text = String::from("[extensions.reload]\n");
    for (name, value) in bounds {
        if name != omitted {
            config_text.push_str(&format!("{name} = {value}\n"));
        }
    }
    let config: TowerConfig = toml::from_str(&config_text).expect("parse partial reload config");
    let owner = WorkspaceDaemonOwner::acquire(workspace.path()).expect("own reload workspace");
    let opts = GlobalOpts {
        workspace_dir: Some(workspace.path().to_path_buf()),
        extensions_dir: Some(workspace.path().join(".tower/extensions")),
    };
    let context = Arc::new(
        build_early_context(&opts, config, &owner).expect("build unconfigured daemon context"),
    );
    let prepared = start_workspace_preparation(Arc::clone(&context))
        .expect("start workspace preparation")
        .join()
        .expect("prepare active extension");
    let host_log = control.join("host_reload.jsonl");
    let offset = fs::metadata(&host_log)
        .expect("host reload log remains readable")
        .len() as usize;

    write_reload_manifest(
        &manifest,
        &helper,
        &ReloadManifestCase {
            control_id: ARGV_SENTINEL,
            scenario: "normal",
            gate: "initialize",
            identity: "test_helper",
            reload: "stateless",
            permissions: &permissions,
        },
    );
    let mut candidate = fs::read_to_string(&manifest).expect("read candidate manifest");
    candidate.push_str(&format!(
        "\n# {REQUEST_SENTINEL} {PATH_SENTINEL} {SECRET_SENTINEL}\n"
    ));
    fs::write(&manifest, candidate).expect("inject private candidate data");

    let response = call_public_reload(&mut ReadinessAwareRegistry::new(Arc::clone(&context)));
    assert_eq!(response["outcome"], "reload_not_configured", "{response}");
    assert_eq!(response["extension"], "test_helper", "{response}");
    assert_eq!(response["previous_build"], Value::Null, "{response}");
    assert_eq!(response["previous_generation"], Value::Null, "{response}");
    assert_eq!(response["reason"], Value::Null, "{response}");
    assert!(
        !control.join(ARGV_SENTINEL).exists(),
        "candidate was spawned"
    );

    let active_pid_path = scoped(&control, "active", "candidate_pid");
    wait_for_path(&active_pid_path);
    let active_pid = fs::read_to_string(&active_pid_path)
        .expect("read active extension pid")
        .trim()
        .parse::<u32>()
        .expect("active extension pid is numeric");
    context.release_prepared();
    drop(prepared);
    wait_for_pid_exit(active_pid);
    drop(context);
    drop(owner);
    WorkspaceDaemonOwner::acquire(workspace.path())
        .expect("workspace ownership is reacquirable after joined shutdown");

    let log = fs::read_to_string(&host_log).expect("reread host reload evidence after shutdown");
    let appended = log.get(offset..).expect("recorded byte offset is valid");
    assert!(
        appended.is_empty(),
        "omitting {omitted} crossed a reload boundary: {appended}"
    );
    assert_t008_reload_response_shape(&response);
    assert_reload_evidence_is_confidential(appended);
}

#[test]
fn unrelated_extensions_remain_responsive_during_reload() {
    use reload::{CandidateScenario, ReloadMilestone, ReloadProcessHarness};

    let mut harness = ReloadProcessHarness::start_gated_sidecars_with_initialize_timeout(
        2,
        Duration::from_secs(5),
    );
    let target = harness.extension_name(0);
    let target_tool = harness.tool_name(0);
    let unrelated_tool = harness.tool_name(1);
    let unrelated_label = harness.active_label(1);
    let private_values = [
        REQUEST_SENTINEL,
        PATH_SENTINEL,
        SECRET_SENTINEL,
        ARGV_SENTINEL,
    ];
    harness.prepare_candidate_with_gate(
        &target,
        CandidateScenario::Normal,
        "initialize",
        &private_values,
    );
    let mut first = harness.first_client();
    let mut second = harness.second_client();
    let reload = harness
        .second_client()
        .call_async("tower_extension_reload", json!({"extension":target}));
    harness.wait_for(ReloadMilestone::CandidateInitializeEntered);

    for client in [&mut first, &mut second] {
        client.wait_for_tools(&[target_tool.clone(), unrelated_tool.clone()]);
        let response = client
            .call(
                &unrelated_tool,
                json!({"request":REQUEST_SENTINEL, "path":PATH_SENTINEL}),
            )
            .response;
        assert_eq!(response["build_label"], unrelated_label);
        assert_reload_evidence_is_confidential(&response.to_string());
    }

    let target_call = harness.first_client().call_async(
        &target_tool,
        json!({"request":REQUEST_SENTINEL, "secret":SECRET_SENTINEL}),
    );
    harness.wait_for(ReloadMilestone::ActiveCallEntered);
    harness.release_candidate("initialize_release");
    harness.wait_for(ReloadMilestone::AdmissionPaused);
    for client in [&mut first, &mut second] {
        client.wait_for_tools(&[target_tool.clone(), unrelated_tool.clone()]);
        let response = client
            .call(&unrelated_tool, json!({"argv":ARGV_SENTINEL}))
            .response;
        assert_eq!(response["build_label"], unrelated_label);
        assert_reload_evidence_is_confidential(&response.to_string());
    }

    harness.release(&target, "invoke_tool_release");
    assert_eq!(
        target_call.wait().response["build_label"],
        harness.active_label(0)
    );
    let activated = reload.wait().response;
    assert_eq!(activated["outcome"], "activated", "{activated}");
    harness.wait_for(ReloadMilestone::AdmissionResumed);
    assert_t008_reload_response_shape(&activated);
    let captured = harness
        .artifacts()
        .into_iter()
        .map(|artifact| artifact.content)
        .chain(std::iter::once(harness.captured_logs()))
        .collect::<Vec<_>>()
        .join("\n");
    assert_reload_evidence_is_confidential(&captured);
    assert_host_reload_records_are_t008_metadata(&host_reload_records(&harness.artifacts()));
    harness.shutdown_and_assert_all_owners_reaped();
}

#[test]
fn reload_without_configured_bounds_does_not_start_candidate() {
    if let Ok(omitted) = std::env::var("TOWER_T017_OMITTED_RELOAD_BOUND") {
        run_reload_without_configured_bound_case(&omitted);
        return;
    }

    use reload::{CandidateScenario, ReloadMilestone, ReloadProcessHarness};

    let mut positive = ReloadProcessHarness::start_gated(1);
    let extension = positive.extension_name(0);
    let tool = positive.tool_name(0);
    let active = positive
        .first_client()
        .call_async(&tool, json!({"request":REQUEST_SENTINEL}));
    positive.wait_for(ReloadMilestone::ActiveCallEntered);
    positive.prepare_candidate(&extension, CandidateScenario::Normal, &[]);
    let reload = positive
        .second_client()
        .call_async("tower_extension_reload", json!({"extension":extension}));
    positive.wait_for(ReloadMilestone::AdmissionPaused);
    positive.release(&positive.extension_name(0), "invoke_tool_release");
    active.wait();
    assert_eq!(reload.wait().response["outcome"], "activated");
    positive.wait_for(ReloadMilestone::AdmissionResumed);
    let positive_records = host_reload_records(&positive.artifacts());
    assert_host_reload_records_are_t008_metadata(&positive_records);
    let milestones = positive_records
        .into_iter()
        .filter_map(|record| record["milestone"].as_str().map(str::to_owned))
        .collect::<BTreeSet<_>>();
    for required in [
        "fence",
        "source_read",
        "pin",
        "spawn",
        "admission_pause_entered",
        "admission_resumed",
    ] {
        assert!(
            milestones.contains(required),
            "missing positive control {required}: {milestones:?}"
        );
    }
    positive.shutdown_and_assert_all_owners_reaped();

    for omitted in [
        "operation_timeout_secs",
        "initialize_timeout_secs",
        "drain_timeout_secs",
        "event_buffer_capacity",
    ] {
        let control = TempDir::new().expect("create isolated omitted-bound controls");
        fs::File::create(control.path().join("host_reload.jsonl"))
            .expect("create readable host reload log before launch");
        let status = Command::new(std::env::current_exe().expect("current integration test"))
            .args([
                "--exact",
                "reload_without_configured_bounds_does_not_start_candidate",
                "--nocapture",
            ])
            .env("TOWER_TEST_HELPER_CONTROL_DIR", control.path())
            .env("TOWER_T017_OMITTED_RELOAD_BOUND", omitted)
            .env("RUST_TEST_THREADS", "1")
            .status()
            .expect("run isolated omitted-bound case");
        assert!(status.success(), "omitted {omitted} case failed: {status}");
    }
}

#[test]
fn daemon_shutdown_cancels_reload_and_reaps_candidate() {
    use reload::{CandidateScenario, ReloadMilestone, ReloadProcessHarness};

    let mut harness =
        ReloadProcessHarness::start_gated_with_initialize_timeout(Duration::from_secs(5));
    let extension = harness.extension_name(0);
    harness.prepare_candidate_with_gate(
        &extension,
        CandidateScenario::Normal,
        "initialize",
        &[
            REQUEST_SENTINEL,
            PATH_SENTINEL,
            SECRET_SENTINEL,
            ARGV_SENTINEL,
        ],
    );
    let reload = harness
        .first_client()
        .call_async("tower_extension_reload", json!({"extension":extension}));
    harness.wait_for(ReloadMilestone::CandidateInitializeEntered);

    let (reload_response, artifacts, logs) = harness.shutdown_during_reload(reload);
    assert_eq!(
        reload_response.get("error"),
        None,
        "reload response: {reload_response}"
    );
    assert_eq!(
        reload_response.pointer("/result/isError"),
        Some(&json!(true)),
        "shutdown must surface the T008 cancellation result: {reload_response}"
    );
    assert_eq!(
        reload_response.pointer("/result/content"),
        Some(&json!([{"type":"text", "text":"tool invocation cancelled"}])),
        "shutdown must surface exactly the cancellation result: {reload_response}"
    );
    assert_reload_evidence_is_confidential(&reload_response.to_string());
    let records = host_reload_records(&artifacts);
    assert!(
        !records.iter().any(|record| {
            matches!(
                record["milestone"].as_str(),
                Some("activate_enqueued" | "admission_pause_entered")
            )
        }),
        "shutdown activated or paused the candidate: {records:?}"
    );
    let captured = artifacts
        .iter()
        .map(|artifact| artifact.content.as_str())
        .chain(std::iter::once(logs.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    assert_reload_evidence_is_confidential(&captured);
    assert_host_reload_records_are_t008_metadata(&records);
}
