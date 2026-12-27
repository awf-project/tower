//! Minimal test-only sidecar extension for spec 23 integration tests.
//!
//! Implements the full Tower JSON-RPC 2.0 extension protocol over stdio:
//!   host → initialize  → this binary → Initialized{tools,events,capabilities}
//!   host → invokeTool  → this binary → ToolResult payload
//!   host → deliverEvent → this binary → Ack
//!   host → shutdown    → this binary → Ack (then exit)
//!
//! The extension exercises the following capabilities, which the host must serve:
//!   - workspace/readFile
//!   - index/get, index/put
//!
//! Tool "echo": returns the params unchanged.
//! Tool "read_file": calls workspace/readFile{path} from params, returns the bytes as a string.
//! Tool "index_roundtrip": calls index/put then index/get, returns the retrieved bytes.
//! Tool "read_bad_path": calls workspace/readFile with the path from params (used to test
//!   denial of traversal/absolute paths — expects the host to return an error).

use std::collections::VecDeque;
use std::env;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, Stdio};
use std::thread;

use extension_protocol::{
    ApplyEditsHostCallTextEdit, Capability, HostCall, InitParams, InitResult, PROTOCOL_VERSION,
    ProtocolError, Response, ToolDecl,
};
use sha2::{Digest as _, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GatePhase {
    Initialize,
    InvokeTool,
    DeliverEvent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReloadScenario {
    Normal,
    CapabilityChange,
    EventChange,
    DescriptionChange,
    SchemaChange,
    MalformedSchema,
    ToolChange,
    CrashOnInitialize,
    InitializeError,
    InitializeHang,
    ExitAfterInitialize,
    CrashOnInvoke,
    MutationDuringInitialize,
    EmitLateResponse,
}

#[derive(Debug)]
struct ReloadFixtureConfig {
    scenario: ReloadScenario,
    gate: Option<GatePhase>,
    build_label: String,
    control_dir: Option<PathBuf>,
    evidence_dir: Option<PathBuf>,
    scoped_controls: bool,
    spawn_descendant: bool,
}

impl ReloadFixtureConfig {
    fn from_process() -> Result<Self, ProtocolError> {
        let mut scenario = env::var("TOWER_TEST_HELPER_SCENARIO")
            .ok()
            .map(|value| parse_scenario(&value))
            .transpose()?
            .unwrap_or(ReloadScenario::Normal);
        let mut gate = env::var("TOWER_TEST_HELPER_GATE")
            .ok()
            .and_then(|value| parse_gate(&value).ok())
            .flatten();
        let mut build_label =
            env::var("TOWER_TEST_HELPER_BUILD_LABEL").unwrap_or_else(|_| "default".to_owned());
        let mut control_id = String::new();
        let mut spawn_descendant = false;

        let mut args = env::args().skip(1);
        while let Some(flag) = args.next() {
            let value = args
                .next()
                .ok_or_else(|| invalid_fixture_config("missing argument value"))?;
            match flag.as_str() {
                "--scenario" => scenario = parse_scenario(&value)?,
                "--gate" => gate = parse_gate(&value)?,
                "--label" => build_label = value,
                "--control-id" => control_id = value,
                "--spawn-descendant" => {
                    spawn_descendant = value
                        .parse()
                        .map_err(|_| invalid_fixture_config("invalid descendant flag"))?
                }
                _ => return Err(invalid_fixture_config("unknown fixture argument")),
            }
        }

        if !is_simple_value(&build_label) {
            return Err(invalid_fixture_config("invalid build label"));
        }
        if !control_id.is_empty() && !is_simple_id(&control_id) {
            return Err(invalid_fixture_config("invalid control id"));
        }

        let scoped_controls = !control_id.is_empty();
        let (control_dir, evidence_dir) = match env::var_os("TOWER_TEST_HELPER_CONTROL_DIR") {
            Some(root) => {
                let root = PathBuf::from(root);
                if !root.is_absolute() || !root.is_dir() {
                    return Err(invalid_gate_control_dir());
                }
                let scoped = if control_id.is_empty() {
                    root.clone()
                } else {
                    root.join(&control_id)
                };
                fs::create_dir_all(&scoped).map_err(|_| invalid_gate_control_dir())?;
                (Some(scoped), Some(root))
            }
            None if !control_id.is_empty() => {
                return Err(invalid_gate_control_dir());
            }
            None => (None, None),
        };

        Ok(Self {
            scenario,
            gate,
            build_label,
            control_dir,
            evidence_dir,
            scoped_controls,
            spawn_descendant,
        })
    }

    fn marker(&self, name: &str, value: &str) -> Result<(), ProtocolError> {
        let Some(control_dir) = &self.control_dir else {
            return Ok(());
        };
        write_marker(control_dir, name, value)
    }

    fn wait_for(&self, name: &str) -> Result<(), ProtocolError> {
        let control_dir = self
            .control_dir
            .as_ref()
            .ok_or_else(invalid_gate_control_dir)?;
        let release = control_dir.join(name);
        while !release.is_file() {
            if !control_dir.is_dir() {
                return Err(invalid_gate_control_dir());
            }
            thread::yield_now();
        }
        Ok(())
    }

    fn wait_for_gate(&self, phase: GatePhase) -> Result<(), ProtocolError> {
        if self.gate != Some(phase) {
            return Ok(());
        }
        let (entered, release) = phase.markers();
        self.marker(entered, &process::id().to_string())?;
        self.wait_for(release)
    }

    fn reload_controls_enabled(&self) -> bool {
        self.scoped_controls
    }
}

#[derive(Debug)]
struct StructuralEventEvidence {
    generation: u64,
    sequence: u64,
    kind: String,
    path_hash: String,
}

#[derive(Debug)]
struct LateResponseEvidence {
    generation: u64,
    request_id: u64,
    completion_status: String,
}

fn parse_scenario(value: &str) -> Result<ReloadScenario, ProtocolError> {
    match value {
        "normal" => Ok(ReloadScenario::Normal),
        "capability_change" => Ok(ReloadScenario::CapabilityChange),
        "event_change" => Ok(ReloadScenario::EventChange),
        "description_change" => Ok(ReloadScenario::DescriptionChange),
        "schema_change" => Ok(ReloadScenario::SchemaChange),
        "malformed_schema" => Ok(ReloadScenario::MalformedSchema),
        "tool_change" => Ok(ReloadScenario::ToolChange),
        "crash_on_initialize" => Ok(ReloadScenario::CrashOnInitialize),
        "initialize_error" => Ok(ReloadScenario::InitializeError),
        "initialize_hang" => Ok(ReloadScenario::InitializeHang),
        "exit_after_initialize" => Ok(ReloadScenario::ExitAfterInitialize),
        "crash_on_invoke" => Ok(ReloadScenario::CrashOnInvoke),
        "mutation_during_initialize" => Ok(ReloadScenario::MutationDuringInitialize),
        "emit_late_response" => Ok(ReloadScenario::EmitLateResponse),
        _ => Err(invalid_fixture_config("invalid reload scenario")),
    }
}

fn parse_gate(value: &str) -> Result<Option<GatePhase>, ProtocolError> {
    match value {
        "none" => Ok(None),
        "initialize" => Ok(Some(GatePhase::Initialize)),
        "invokeTool" => Ok(Some(GatePhase::InvokeTool)),
        "deliverEvent" => Ok(Some(GatePhase::DeliverEvent)),
        _ => Err(invalid_fixture_config("invalid fixture gate")),
    }
}

fn is_simple_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 64 && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn is_simple_value(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn invalid_fixture_config(message: &str) -> ProtocolError {
    ProtocolError {
        code: -32602,
        message: message.to_owned(),
        data: None,
    }
}

fn parse_init_params(value: serde_json::Value) -> Result<InitParams, ProtocolError> {
    let protocol_version = value
        .get("protocol_version")
        .and_then(serde_json::Value::as_u64)
        .and_then(|version| u32::try_from(version).ok())
        .ok_or_else(|| invalid_fixture_config("bad InitParams: invalid protocol_version"))?;
    let client_info = match value.get("client_info") {
        Some(value) => value
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| invalid_fixture_config("bad InitParams: invalid client_info"))?,
        None => String::new(),
    };
    Ok(InitParams {
        protocol_version,
        client_info,
        extension_config: value.get("extension_config").cloned(),
    })
}

impl GatePhase {
    fn markers(self) -> (&'static str, &'static str) {
        match self {
            Self::Initialize => ("initialize_entered", "initialize_release"),
            Self::InvokeTool => ("invoke_tool_entered", "invoke_tool_release"),
            Self::DeliverEvent => ("deliver_event_entered", "deliver_event_release"),
        }
    }
}

fn write_marker(control_dir: &Path, name: &str, value: &str) -> Result<(), ProtocolError> {
    let staged = control_dir.join(format!(".{name}.{}.tmp", process::id()));
    fs::write(&staged, value).map_err(|_| invalid_gate_control_dir())?;
    fs::rename(&staged, control_dir.join(name)).map_err(|_| invalid_gate_control_dir())
}

fn append_json_line(
    control_dir: &Path,
    name: &str,
    value: &serde_json::Value,
) -> Result<(), ProtocolError> {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(control_dir.join(name))
        .map_err(|_| invalid_gate_control_dir())?;
    writeln!(file, "{value}").map_err(|_| invalid_gate_control_dir())
}

fn invalid_gate_control_dir() -> ProtocolError {
    ProtocolError {
        code: -32602,
        message: "invalid test-helper gate control directory".to_owned(),
        data: None,
    }
}

fn main() {
    if env::var_os("TOWER_TEST_HELPER_DESCENDANT").is_some() {
        loop {
            thread::park();
        }
    }
    let config = ReloadFixtureConfig::from_process().unwrap_or_else(|error| {
        eprintln!("{}", error.message);
        process::exit(2);
    });
    if let Err(error) = config.marker("candidate_pid", &process::id().to_string()) {
        eprintln!("{}", error.message);
        process::exit(2);
    }
    let _descendant = spawn_descendant(&config).unwrap_or_else(|error| {
        eprintln!("{}", error.message);
        process::exit(2);
    });
    if let Some(marker) = env::var_os("TOWER_TEST_HELPER_STARTED") {
        fs::write(marker, std::process::id().to_string()).expect("write fixture startup marker");
    }
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();

    let mut lines = stdin.lock().lines();
    let mut queued = VecDeque::new();
    let mut completion_ordinal = 0_u64;
    let mut last_completed_request = None;
    let mut last_event = None;

    loop {
        let envelope = match next_envelope(&mut lines, &mut queued) {
            Ok(Some(envelope)) => envelope,
            Ok(None) => break,
            Err(_) => continue,
        };

        let id = envelope.get("id").cloned();
        let method = envelope
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();

        // Parse typed request from `params` (our messages use the typed Request enum
        // embedded in the params field, or directly as the whole payload).
        // The host sends Request as the JSON-RPC params value.
        // Request uses the adjacent `type` plus `data` tagging defined by the protocol crate.
        // We receive the full envelope; params contains the Request payload.
        let params_val = envelope
            .get("params")
            .cloned()
            .unwrap_or(serde_json::Value::Null);

        match method.as_str() {
            "initialize" => {
                // params is InitParams directly (not wrapped in Request enum)
                let init_params = match parse_init_params(params_val) {
                    Ok(params) => params,
                    Err(error) => {
                        send_error(&mut out, &id, error.code, &error.message);
                        continue;
                    }
                };

                // Protocol version check (UN1): reject mismatched version.
                if init_params.protocol_version != PROTOCOL_VERSION {
                    send_error(
                        &mut out,
                        &id,
                        -32600,
                        &format!(
                            "protocol version mismatch: host={} extension={}",
                            init_params.protocol_version, PROTOCOL_VERSION
                        ),
                    );
                    continue;
                }

                if let Err(error) = config.wait_for_gate(GatePhase::Initialize) {
                    send_error(&mut out, &id, error.code, &error.message);
                    continue;
                }

                match config.scenario {
                    ReloadScenario::CrashOnInitialize => {
                        let _ = config.marker("crash_triggered", "status=crashed");
                        out.flush().ok();
                        process::exit(70);
                    }
                    ReloadScenario::InitializeError => {
                        send_error(&mut out, &id, -32000, "controlled initialize failure");
                        out.flush().ok();
                        continue;
                    }
                    ReloadScenario::InitializeHang => loop {
                        thread::park();
                    },
                    ReloadScenario::MutationDuringInitialize => {
                        if let Err(error) = config.marker("mutation_attempted", "status=attempted")
                        {
                            send_error(&mut out, &id, error.code, &error.message);
                            continue;
                        }
                        let call_id = serde_json::json!(9200_u64);
                        let call = HostCall::RequestApplyEdits {
                            path: "fixture-probe".to_owned(),
                            expected_version: "0".repeat(64),
                            edits: vec![ApplyEditsHostCallTextEdit {
                                start_byte: 0,
                                end_byte: 0,
                                replacement: String::new(),
                            }],
                            dry_run: true,
                        };
                        send_host_call(&mut out, &call_id, "workspace/applyEdits", &call);
                        out.flush().unwrap();
                        let _ = read_host_response(&mut lines, &mut queued, &call_id);
                    }
                    _ => {}
                }

                let result = fixture_contract(config.scenario);
                let resp = Response::Initialized(result);
                send_response(&mut out, &id, &resp);
                out.flush().unwrap();
                if let Err(error) = config.marker("initialize_completed", "status=completed") {
                    eprintln!("{}", error.message);
                    process::exit(2);
                }
                if config.scenario == ReloadScenario::ExitAfterInitialize {
                    if config.wait_for("exit_release").is_err() {
                        process::exit(2);
                    }
                    let _ = config.marker("exit_after_initialize", "status=exited");
                    return;
                }
            }
            "invokeTool" => {
                if let Err(error) = config.wait_for_gate(GatePhase::InvokeTool) {
                    send_error(&mut out, &id, error.code, &error.message);
                    continue;
                }
                if config.scenario == ReloadScenario::CrashOnInvoke {
                    let should_crash = config.control_dir.as_ref().is_some_and(|control_dir| {
                        fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(control_dir.join("crash_triggered"))
                            .and_then(|mut file| file.write_all(b"status=crashed"))
                            .is_ok()
                    });
                    if should_crash {
                        out.flush().ok();
                        process::exit(71);
                    }
                }
                let tool_name = params_val
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned();
                let tool_params = params_val
                    .get("params")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);

                match tool_name.as_str() {
                    "echo" => {
                        completion_ordinal += 1;
                        let payload = if config.reload_controls_enabled() {
                            serde_json::json!({
                                "build_label": config.build_label,
                                "completion_ordinal": completion_ordinal,
                            })
                        } else {
                            tool_params
                        };
                        let resp = Response::ToolResult(payload);
                        send_response(&mut out, &id, &resp);
                        last_completed_request = id.as_ref().and_then(serde_json::Value::as_u64);
                    }
                    "read_file" => {
                        let path = tool_params
                            .get("path")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_owned();

                        // Make a host call: workspace/readFile
                        let host_call = HostCall::ReadFile {
                            path: path.clone(),
                            strict: None,
                        };
                        let call_id = serde_json::json!(9001_u64);
                        send_host_call(&mut out, &call_id, "workspace/readFile", &host_call);
                        out.flush().unwrap();

                        // Read host response
                        match read_host_response(&mut lines, &mut queued, &call_id) {
                            Ok(result_val) => {
                                let resp = Response::ToolResult(result_val);
                                send_response(&mut out, &id, &resp);
                            }
                            Err(error) => {
                                let resp = Response::Error(ProtocolError {
                                    code: -32000,
                                    message: error.message,
                                    data: None,
                                });
                                send_response(&mut out, &id, &resp);
                            }
                        }
                    }
                    "index_roundtrip" => {
                        let key = tool_params
                            .get("key")
                            .and_then(|v| v.as_str())
                            .unwrap_or("test-key")
                            .to_owned();
                        let value = tool_params
                            .get("value")
                            .and_then(|v| v.as_str())
                            .unwrap_or("test-bytes")
                            .to_owned();

                        // index/put
                        let put_call = HostCall::IndexPut {
                            key: key.clone(),
                            bytes: value.as_bytes().to_vec(),
                        };
                        let put_id = serde_json::json!(9002_u64);
                        send_host_call(&mut out, &put_id, "index/put", &put_call);
                        out.flush().unwrap();

                        match read_host_response(&mut lines, &mut queued, &put_id) {
                            Ok(_) => {}
                            Err(error) => {
                                let resp = Response::Error(ProtocolError {
                                    code: -32000,
                                    message: format!("index/put failed: {}", error.message),
                                    data: None,
                                });
                                send_response(&mut out, &id, &resp);
                                continue;
                            }
                        }

                        // index/get
                        let get_call = HostCall::IndexGet { key: key.clone() };
                        let get_id = serde_json::json!(9003_u64);
                        send_host_call(&mut out, &get_id, "index/get", &get_call);
                        out.flush().unwrap();

                        match read_host_response(&mut lines, &mut queued, &get_id) {
                            Ok(result_val) => {
                                let resp = Response::ToolResult(result_val);
                                send_response(&mut out, &id, &resp);
                            }
                            Err(error) => {
                                let resp = Response::Error(ProtocolError {
                                    code: -32000,
                                    message: format!("index/get failed: {}", error.message),
                                    data: None,
                                });
                                send_response(&mut out, &id, &resp);
                            }
                        }
                    }
                    "read_bad_path" => {
                        let path = tool_params
                            .get("path")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_owned();

                        let host_call = HostCall::ReadFile { path, strict: None };
                        let call_id = serde_json::json!(9004_u64);
                        send_host_call(&mut out, &call_id, "workspace/readFile", &host_call);
                        out.flush().unwrap();

                        // Expect this to come back as an error from the host.
                        match read_host_response(&mut lines, &mut queued, &call_id) {
                            Ok(v) => {
                                // Unexpectedly succeeded — return the value
                                let resp = Response::ToolResult(v);
                                send_response(&mut out, &id, &resp);
                            }
                            Err(error) => {
                                // Return the denial message so tests can assert on it
                                let resp = Response::Error(ProtocolError {
                                    code: -32000,
                                    message: error.message,
                                    data: None,
                                });
                                send_response(&mut out, &id, &resp);
                            }
                        }
                    }
                    "agent_memory_undeclared" => {
                        let calls = [
                            ("agent_memory/storage/get", HostCall::AgentMemoryStorageGet {
                                request: extension_protocol::messages::AgentMemoryGetRequest { key: vec![1] },
                            }),
                            ("agent_memory/storage/scan", HostCall::AgentMemoryStorageScan {
                                request: extension_protocol::messages::AgentMemoryScanRequest {
                                    prefix: vec![], cursor: None, limit: 1,
                                },
                            }),
                            ("agent_memory/storage/transact", HostCall::AgentMemoryStorageTransact {
                                request: extension_protocol::messages::AgentMemoryTransactionRequest {
                                    conditions: vec![], mutations: vec![],
                                },
                            }),
                        ];
                        let mut denials = Vec::new();
                        for (offset, (method, call)) in calls.into_iter().enumerate() {
                            let call_id = serde_json::json!(9100_u64 + offset as u64);
                            send_host_call(&mut out, &call_id, method, &call);
                            out.flush().unwrap();
                            match read_host_response(&mut lines, &mut queued, &call_id) {
                                Ok(value) => denials.push(value),
                                Err(error) => denials.push(serde_json::json!({
                                    "code": error.code,
                                    "message": error.message,
                                })),
                            }
                        }
                        send_response(
                            &mut out,
                            &id,
                            &Response::ToolResult(
                                serde_json::json!({"denials": denials, "pid": std::process::id()}),
                            ),
                        );
                        if tool_params["exit_after_probe"] == true {
                            out.flush().unwrap();
                            break;
                        }
                    }
                    other => {
                        send_error(&mut out, &id, -32601, &format!("unknown tool: {other}"));
                    }
                }
            }
            "deliverEvent" => {
                if let Err(error) = config.wait_for_gate(GatePhase::DeliverEvent) {
                    send_error(&mut out, &id, error.code, &error.message);
                    continue;
                }
                match record_delivered_event(&config, &params_val) {
                    Ok(evidence) => {
                        last_event = evidence;
                        send_response(&mut out, &id, &Response::Ack);
                    }
                    Err(error) => {
                        send_error(&mut out, &id, error.code, &error.message);
                    }
                }
            }
            "shutdown" => {
                emit_late_response(
                    &config,
                    &mut out,
                    last_completed_request,
                    last_event.as_ref(),
                    completion_ordinal,
                );
                let resp = Response::Ack;
                send_response(&mut out, &id, &resp);
                out.flush().unwrap();
                break;
            }
            other => {
                send_error(&mut out, &id, -32601, &format!("unknown method: {other}"));
            }
        }
        out.flush().unwrap();
    }
}

fn fixture_contract(scenario: ReloadScenario) -> InitResult {
    let mut result = InitResult {
        tools: vec![
            ToolDecl {
                name: "echo".to_owned(),
                description: "Echo params back".to_owned(),
                schema_json: "{}".to_owned(),
            },
            ToolDecl {
                name: "read_file".to_owned(),
                description: "Call workspace/readFile with path from params".to_owned(),
                schema_json: "{}".to_owned(),
            },
            ToolDecl {
                name: "index_roundtrip".to_owned(),
                description: "Put then get from AST index".to_owned(),
                schema_json: "{}".to_owned(),
            },
            ToolDecl {
                name: "read_bad_path".to_owned(),
                description: "Attempt to read a bad path (for denial tests)".to_owned(),
                schema_json: "{}".to_owned(),
            },
            ToolDecl {
                name: "agent_memory_undeclared".to_owned(),
                description: "Issue every storage HostCall without declaring capability".to_owned(),
                schema_json: "{}".to_owned(),
            },
        ],
        events: vec![
            "event/fileIndexed".to_owned(),
            "event/fileChanged".to_owned(),
        ],
        capabilities: vec![
            Capability::ReadFile,
            Capability::IndexGet,
            Capability::IndexPut,
            Capability::Log,
        ],
    };

    match scenario {
        ReloadScenario::CapabilityChange => {
            result
                .capabilities
                .retain(|capability| *capability != Capability::Log);
        }
        ReloadScenario::EventChange => {
            result.events.retain(|event| event != "event/fileChanged");
        }
        ReloadScenario::DescriptionChange => {
            result.tools[0].description = "Echo structural fixture result".to_owned();
        }
        ReloadScenario::SchemaChange => {
            result.tools[0].schema_json = r#"{"type":"object"}"#.to_owned();
        }
        ReloadScenario::MalformedSchema => {
            result.tools[0].schema_json = "{".to_owned();
        }
        ReloadScenario::ToolChange => {
            result.tools.remove(0);
        }
        _ => {}
    }

    result
}

fn emit_late_response(
    config: &ReloadFixtureConfig,
    out: &mut impl Write,
    last_completed_request: Option<u64>,
    last_event: Option<&StructuralEventEvidence>,
    mut completion_ordinal: u64,
) {
    if config.scenario == ReloadScenario::EmitLateResponse {
        if config.wait_for("late_release").is_err() {
            process::exit(2);
        }
        if let Some(request_id) = last_completed_request {
            completion_ordinal += 1;
            let evidence = LateResponseEvidence {
                generation: last_event.map_or(0, |event| event.generation),
                request_id,
                completion_status: "completed".to_owned(),
            };
            if let Some(evidence_dir) = &config.evidence_dir {
                let value = serde_json::json!({
                    "generation": evidence.generation,
                    "request_id": evidence.request_id,
                    "completion_status": evidence.completion_status,
                });
                if let Err(error) = append_json_line(evidence_dir, "reload-evidence.jsonl", &value)
                {
                    eprintln!("{}", error.message);
                    process::exit(2);
                }
            }
            send_response(
                out,
                &Some(serde_json::json!(request_id)),
                &Response::ToolResult(serde_json::json!({
                    "build_label": config.build_label,
                    "completion_ordinal": completion_ordinal,
                })),
            );
        }
    }
}

fn spawn_descendant(config: &ReloadFixtureConfig) -> Result<Option<Child>, ProtocolError> {
    if !config.spawn_descendant {
        return Ok(None);
    }
    let child = Command::new(
        env::current_exe().map_err(|_| invalid_fixture_config("missing fixture executable"))?,
    )
    .env("TOWER_TEST_HELPER_DESCENDANT", "1")
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .map_err(|_| invalid_fixture_config("failed to spawn fixture descendant"))?;
    config.marker("descendant_pid", &child.id().to_string())?;
    Ok(Some(child))
}

fn record_delivered_event(
    config: &ReloadFixtureConfig,
    event: &serde_json::Value,
) -> Result<Option<StructuralEventEvidence>, ProtocolError> {
    let Some(control_dir) = &config.control_dir else {
        return Ok(None);
    };
    let kind = match event.get("type").and_then(serde_json::Value::as_str) {
        Some("FileIndexed") => "event/fileIndexed",
        Some("FileChanged") => "event/fileChanged",
        Some("FileDeleted") => "event/fileDeleted",
        _ => return Err(invalid_fixture_config("invalid delivered event kind")),
    };
    let path = event
        .get("path")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| invalid_fixture_config("missing delivered event path"))?;
    let direct_metadata = event
        .get("generation")
        .and_then(serde_json::Value::as_u64)
        .zip(event.get("sequence").and_then(serde_json::Value::as_u64));
    let (generation, sequence) = match direct_metadata {
        Some(metadata) => metadata,
        None if !config.scoped_controls => return Ok(None),
        None => {
            let metadata_path = control_dir.join("event_delivery.json");
            let metadata = fs::read_to_string(&metadata_path)
                .map_err(|_| invalid_fixture_config("missing delivered event ownership"))?;
            let metadata: serde_json::Value = serde_json::from_str(&metadata)
                .map_err(|_| invalid_fixture_config("invalid delivered event ownership"))?;
            fs::remove_file(metadata_path)
                .map_err(|_| invalid_fixture_config("invalid delivered event ownership"))?;
            let generation = metadata
                .get("generation")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| invalid_fixture_config("invalid delivered event generation"))?;
            let sequence = metadata
                .get("sequence")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| invalid_fixture_config("invalid delivered event sequence"))?;
            if metadata.get("kind").and_then(serde_json::Value::as_str) != Some(kind) {
                return Err(invalid_fixture_config("delivered event kind mismatch"));
            }
            (generation, sequence)
        }
    };
    let evidence = StructuralEventEvidence {
        generation,
        sequence,
        kind: kind.to_owned(),
        path_hash: hash_path(path),
    };
    let evidence_dir = config.evidence_dir.as_ref().unwrap_or(control_dir);
    let evidence_name = if config.reload_controls_enabled() {
        "reload-evidence.jsonl".to_owned()
    } else {
        format!("delivered-events-{}.jsonl", process::id())
    };
    append_json_line(
        evidence_dir,
        &evidence_name,
        &serde_json::json!({
            "generation": evidence.generation,
            "sequence": evidence.sequence,
            "kind": evidence.kind,
            "path_hash": evidence.path_hash,
        }),
    )?;
    Ok(Some(evidence))
}

fn hash_path(path: &str) -> String {
    Sha256::digest(path.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn next_envelope(
    lines: &mut impl Iterator<Item = Result<String, io::Error>>,
    queued: &mut VecDeque<serde_json::Value>,
) -> Result<Option<serde_json::Value>, String> {
    if let Some(envelope) = queued.pop_front() {
        return Ok(Some(envelope));
    }

    loop {
        let line = match lines.next() {
            Some(Ok(line)) => line,
            Some(Err(error)) => return Err(format!("stdin error: {error}")),
            None => return Ok(None),
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        return serde_json::from_str(line)
            .map(Some)
            .map_err(|error| format!("parse error: {error}"));
    }
}

fn send_response(out: &mut impl Write, id: &Option<serde_json::Value>, resp: &Response) {
    let result = serde_json::to_value(resp).expect("serialize Response");
    let envelope = if let Some(id_val) = id {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": result,
        })
    } else {
        serde_json::json!({
            "jsonrpc": "2.0",
            "result": result,
        })
    };
    let s = serde_json::to_string(&envelope).expect("serialize envelope");
    writeln!(out, "{s}").unwrap();
}

fn send_error(out: &mut impl Write, id: &Option<serde_json::Value>, code: i32, msg: &str) {
    let envelope = if let Some(id_val) = id {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "error": {"code": code, "message": msg},
        })
    } else {
        serde_json::json!({
            "jsonrpc": "2.0",
            "error": {"code": code, "message": msg},
        })
    };
    let s = serde_json::to_string(&envelope).expect("serialize error");
    writeln!(out, "{s}").unwrap();
}

/// Send a host capability call (the extension is the requester here).
fn send_host_call(out: &mut impl Write, id: &serde_json::Value, method: &str, call: &HostCall) {
    let params = serde_json::to_value(call).expect("serialize HostCall");
    let envelope = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    let s = serde_json::to_string(&envelope).expect("serialize host call");
    writeln!(out, "{s}").unwrap();
}

/// A host response error preserved for test scenarios that need its JSON-RPC code.
struct HostResponseError {
    code: Option<i64>,
    message: String,
}

/// Read the next non-blank line from stdin and parse it as a host response matching `expected_id`.
fn read_host_response(
    lines: &mut impl Iterator<Item = Result<String, io::Error>>,
    queued: &mut VecDeque<serde_json::Value>,
    expected_id: &serde_json::Value,
) -> Result<serde_json::Value, HostResponseError> {
    loop {
        let line = match lines.next() {
            Some(Ok(l)) => l,
            Some(Err(e)) => {
                return Err(HostResponseError {
                    code: None,
                    message: format!("stdin error: {e}"),
                });
            }
            None => {
                return Err(HostResponseError {
                    code: None,
                    message: "stdin closed while waiting for host response".to_owned(),
                });
            }
        };
        let line = line.trim().to_owned();
        if line.is_empty() {
            continue;
        }

        let envelope: serde_json::Value =
            serde_json::from_str(&line).map_err(|e| HostResponseError {
                code: None,
                message: format!("parse error: {e}"),
            })?;

        // Request and response IDs are independent in each direction. Always
        // preserve inbound requests, even when the host happens to reuse the
        // fixture's outstanding HostCall ID.
        if envelope.get("method").is_some() {
            queued.push_back(envelope);
            continue;
        }

        // Check this is the response for our call.
        if envelope.get("id") != Some(expected_id) {
            queued.push_back(envelope);
            continue;
        }

        let result = envelope.get("result");
        let error = envelope.get("error");
        return match (result, error) {
            (Some(result), None) => Ok(result.clone()),
            (None, Some(error)) => Err(HostResponseError {
                code: error.get("code").and_then(|value| value.as_i64()),
                message: error
                    .get("message")
                    .and_then(|value| value.as_str())
                    .unwrap_or("unknown error")
                    .to_owned(),
            }),
            _ => Err(HostResponseError {
                code: None,
                message: "malformed host response (expected exactly one of result or error)"
                    .to_owned(),
            }),
        };
    }
}
