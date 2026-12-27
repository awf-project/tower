use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use core_engine::adapters::daemon::socket::{WorkspaceDaemonOwner, socket_path};
use core_engine::adapters::daemon::wire::{ClientRole, ControlRequest, ControlResponse, Handshake};
use serde_json::{Value, json};
use tempfile::TempDir;

const PROCESS_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum ReloadMilestone {
    AdmissionPaused,
    AdmissionResumed,
    CandidateInitializeEntered,
    CandidateEventEntered,
    CandidateInitialized,
    ActiveCallEntered,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct ReloadArtifact {
    pub(crate) path: PathBuf,
    pub(crate) content: String,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReloadCall {
    pub(crate) response: Value,
}

pub(crate) struct PendingReloadCall {
    request_id: u64,
    response: Receiver<Value>,
    _client: ReloadMcpClient,
}

pub(crate) struct RetainedReloadCall {
    request_id: u64,
    response: Receiver<Value>,
    client: ReloadMcpClient,
    pub(crate) call: ReloadCall,
}

impl PendingReloadCall {
    pub(crate) fn wait(self) -> ReloadCall {
        let frame = self
            .response
            .recv_timeout(PROCESS_TIMEOUT)
            .expect("MCP call did not complete before the process-test deadline");
        assert_single_completion(self.request_id, &self.response);
        assert!(frame.get("error").is_none(), "MCP request failed: {frame}");
        let text = frame["result"]["content"][0]["text"]
            .as_str()
            .expect("tool did not return JSON text");
        let response = serde_json::from_str(text).expect("tool returned invalid JSON");
        ReloadCall { response }
    }

    pub(crate) fn wait_raw_once(self) -> Value {
        let frame = self
            .response
            .recv_timeout(PROCESS_TIMEOUT)
            .expect("MCP call did not complete before the process-test deadline");
        assert_single_completion(self.request_id, &self.response);
        frame
    }

    pub(crate) fn wait_retaining_completion(self) -> RetainedReloadCall {
        let frame = self
            .response
            .recv_timeout(PROCESS_TIMEOUT)
            .expect("MCP call did not complete before the process-test deadline");
        assert!(frame.get("error").is_none(), "MCP request failed: {frame}");
        let text = frame["result"]["content"][0]["text"]
            .as_str()
            .expect("tool did not return JSON text");
        let response = serde_json::from_str(text).expect("tool returned invalid JSON");
        RetainedReloadCall {
            request_id: self.request_id,
            response: self.response,
            client: self._client,
            call: ReloadCall { response },
        }
    }
}

impl RetainedReloadCall {
    pub(crate) fn assert_no_additional_completion(self) {
        assert_single_completion_after_boundary(self.request_id, &self.response);
        self.client
            .core
            .pending
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&self.request_id);
    }
}

fn assert_single_completion(request_id: u64, response: &Receiver<Value>) {
    match response.try_recv() {
        Err(TryRecvError::Empty | TryRecvError::Disconnected) => {}
        Ok(duplicate) => panic!(
            "one admitted MCP request produced more than one completion for id {request_id}: {duplicate}"
        ),
    }
}

fn assert_single_completion_after_boundary(request_id: u64, response: &Receiver<Value>) {
    match response.recv_timeout(Duration::from_millis(250)) {
        Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => {}
        Ok(duplicate) => panic!(
            "one admitted MCP request produced more than one completion for id {request_id}: {duplicate}"
        ),
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum CandidateScenario {
    Normal,
    CrashOnInvoke,
    EmitLateResponse,
    CrashOnInitialize,
    InitializeHang,
    InitializeError,
    ExitAfterInitialize,
    CapabilityChange,
    EventChange,
    DescriptionChange,
    SchemaChange,
    MalformedSchema,
    ToolChange,
    ManifestIdentityChange,
    ManifestReloadPolicyChange,
    ManifestPermissionsChange,
    UnsupportedActiveManifest,
    StateOwnedTarget,
    MutationDuringInitialize,
}

impl CandidateScenario {
    fn fixture_name(self) -> &'static str {
        match self {
            Self::CrashOnInvoke => "crash_on_invoke",
            Self::EmitLateResponse => "emit_late_response",
            Self::CrashOnInitialize => "crash_on_initialize",
            Self::InitializeHang => "initialize_hang",
            Self::InitializeError => "initialize_error",
            Self::ExitAfterInitialize => "exit_after_initialize",
            Self::CapabilityChange => "capability_change",
            Self::EventChange => "event_change",
            Self::DescriptionChange => "description_change",
            Self::SchemaChange => "schema_change",
            Self::MalformedSchema => "malformed_schema",
            Self::ToolChange => "tool_change",
            Self::MutationDuringInitialize => "mutation_during_initialize",
            Self::Normal
            | Self::ManifestIdentityChange
            | Self::ManifestReloadPolicyChange
            | Self::ManifestPermissionsChange
            | Self::UnsupportedActiveManifest
            | Self::StateOwnedTarget => "normal",
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct ActiveReloadState {
    pub(crate) build: String,
    pub(crate) generation: String,
}

struct ClientCore {
    writer: Mutex<UnixStream>,
    pending: Mutex<HashMap<u64, SyncSender<Value>>>,
    next_id: AtomicU64,
}

#[derive(Clone)]
pub(crate) struct ReloadMcpClient {
    core: Arc<ClientCore>,
}

impl ReloadMcpClient {
    fn connect(workspace: &Path) -> Self {
        let deadline = Instant::now() + PROCESS_TIMEOUT;
        let mut stream = loop {
            match UnixStream::connect(socket_path(workspace)) {
                Ok(stream) => break stream,
                Err(error) => {
                    assert!(
                        Instant::now() < deadline,
                        "daemon never published its socket: {error}"
                    );
                    thread::yield_now();
                }
            }
        };
        stream
            .write_all(Handshake::new(ClientRole::Mcp).to_line().as_bytes())
            .expect("send MCP handshake");
        let reader = stream.try_clone().expect("clone MCP stream");
        let core = Arc::new(ClientCore {
            writer: Mutex::new(stream),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        });
        let reader_core = Arc::clone(&core);
        thread::spawn(move || {
            for line in BufReader::new(reader).lines() {
                let Ok(line) = line else { break };
                let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let Some(id) = frame.get("id").and_then(Value::as_u64) else {
                    continue;
                };
                if let Some(sender) = reader_core
                    .pending
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .get(&id)
                    .cloned()
                {
                    // Retain the sender after the first response so duplicate response
                    // frames remain observable by the scenario's completion assertion.
                    let _ = sender.try_send(frame);
                }
            }
            reader_core
                .pending
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clear();
        });
        let client = Self { core };
        let initialized = client.request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "reload-process-test", "version": "1"}
            }),
        );
        assert!(initialized["result"].is_object(), "{initialized}");
        client.notify("notifications/initialized", json!({}));
        client
    }

    fn send(&self, method: &str, params: Value) -> (u64, Receiver<Value>) {
        let id = self.core.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = mpsc::sync_channel(2);
        self.core
            .pending
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(id, sender);
        let frame = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
        let write_result = {
            let mut writer = self
                .core
                .writer
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            writeln!(writer, "{frame}").and_then(|_| writer.flush())
        };
        if write_result.is_err() {
            self.core
                .pending
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(&id);
        }
        assert!(
            write_result.is_ok(),
            "send MCP request: {}",
            write_result
                .as_ref()
                .expect_err("failed MCP write supplies an error")
        );
        (id, receiver)
    }

    fn request(&self, method: &str, params: Value) -> Value {
        self.send(method, params)
            .1
            .recv_timeout(PROCESS_TIMEOUT)
            .expect("MCP response deadline")
    }

    fn notify(&self, method: &str, params: Value) {
        let frame = json!({"jsonrpc":"2.0", "method":method, "params":params});
        let mut writer = self
            .core
            .writer
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        writeln!(writer, "{frame}").expect("send MCP notification");
        writer.flush().expect("flush MCP notification");
    }

    pub(crate) fn wait_for_tools(&self, names: &[String]) {
        let deadline = Instant::now() + PROCESS_TIMEOUT;
        loop {
            let response = self.request("tools/list", json!({}));
            let tools = response["result"]["tools"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            if names
                .iter()
                .all(|name| tools.iter().any(|tool| tool["name"] == *name))
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "extension tools were never published: {response}"
            );
            thread::yield_now();
        }
    }

    pub(crate) fn call(&mut self, tool: &str, arguments: Value) -> ReloadCall {
        self.call_async(tool, arguments).wait()
    }

    pub(crate) fn call_async(&self, tool: &str, arguments: Value) -> PendingReloadCall {
        let (request_id, response) =
            self.send("tools/call", json!({"name":tool, "arguments":arguments}));
        PendingReloadCall {
            request_id,
            response,
            _client: self.clone(),
        }
    }
}

struct ExtensionFixture {
    name: String,
    tool: String,
    active_control: String,
    active_label: String,
    manifest: PathBuf,
    active_gate: &'static str,
    active_reload: &'static str,
}

pub(crate) struct ReloadProcessHarness {
    workspace: TempDir,
    control: TempDir,
    daemon: Option<Child>,
    stderr_path: PathBuf,
    helper: PathBuf,
    extensions: Vec<ExtensionFixture>,
    active_states: Vec<ActiveReloadState>,
    owner_pids: Vec<u32>,
    candidate_controls: Vec<String>,
    release_threads: Vec<JoinHandle<()>>,
    pause_observed: Mutex<(Option<Instant>, Option<Instant>)>,
}

impl ReloadProcessHarness {
    pub(crate) fn start(sidecars: usize) -> Self {
        Self::start_internal(
            sidecars,
            Duration::from_secs(1),
            Duration::from_secs(2),
            32,
            false,
            None,
        )
    }

    pub(crate) fn start_gated(sidecars: usize) -> Self {
        Self::start_internal(
            sidecars,
            Duration::from_secs(1),
            Duration::from_secs(2),
            32,
            true,
            None,
        )
    }

    pub(crate) fn start_gated_with_initialize_timeout(timeout: Duration) -> Self {
        Self::start_internal(1, timeout, Duration::from_secs(2), 32, true, None)
    }

    pub(crate) fn start_gated_sidecars_with_initialize_timeout(
        sidecars: usize,
        timeout: Duration,
    ) -> Self {
        Self::start_internal(sidecars, timeout, Duration::from_secs(2), 32, true, None)
    }

    pub(crate) fn start_for_scenario(sidecars: usize, scenario: CandidateScenario) -> Self {
        Self::start_internal(
            sidecars,
            Duration::from_secs(1),
            Duration::from_secs(2),
            32,
            false,
            Some(scenario),
        )
    }

    pub(crate) fn start_with_drain_timeout(sidecars: usize, drain_timeout: Duration) -> Self {
        Self::start_internal(
            sidecars,
            Duration::from_secs(1),
            drain_timeout,
            32,
            true,
            None,
        )
    }

    pub(crate) fn start_with_event_buffer_capacity(capacity: usize) -> Self {
        Self::start_internal(
            1,
            Duration::from_secs(5),
            Duration::from_secs(2),
            capacity,
            false,
            None,
        )
    }

    fn start_internal(
        sidecars: usize,
        initialize_timeout: Duration,
        drain_timeout: Duration,
        event_buffer_capacity: usize,
        gate_first: bool,
        initial_scenario: Option<CandidateScenario>,
    ) -> Self {
        assert!(sidecars > 0, "at least one sidecar is required");
        let workspace = TempDir::new().expect("create isolated reload workspace");
        let control = TempDir::new().expect("create isolated reload controls");
        let helper = workspace_root().join("target/debug/test_helper_extension");
        assert!(
            helper.is_file(),
            "build test_helper_extension before running reload tests: {}",
            helper.display()
        );
        let extension_root = workspace.path().join(".tower/extensions");
        fs::create_dir_all(&extension_root).expect("create extension root");
        let extensions = Self::create_packages(
            &extension_root,
            &helper,
            sidecars,
            gate_first,
            initial_scenario,
        );
        let drain_secs = drain_timeout.as_secs().max(1);
        let initialize_secs = initialize_timeout.as_secs().max(1);
        fs::create_dir_all(workspace.path().join(".tower")).expect("create tower config directory");
        fs::write(
            workspace.path().join(".tower/config.toml"),
            format!(
                "[daemon]\nidle_timeout_secs = 30\n[extensions.reload]\noperation_timeout_secs = 10\ninitialize_timeout_secs = {initialize_secs}\ndrain_timeout_secs = {drain_secs}\nevent_buffer_capacity = {event_buffer_capacity}\n"
            ),
        )
        .expect("write reload configuration");
        let stderr_path = control.path().join("daemon.stderr");
        let stderr = fs::File::create(&stderr_path).expect("capture daemon stderr");
        let daemon = Command::new(env!("CARGO_BIN_EXE_tower"))
            .args([
                "daemon",
                "--workspace-dir",
                workspace.path().to_str().expect("UTF-8 workspace path"),
                "--extensions-dir",
                extension_root.to_str().expect("UTF-8 extension path"),
            ])
            .env("TOWER_TEST_HELPER_CONTROL_DIR", control.path())
            .env(
                "TOWER_TEST_HELPER_SECRET_SENTINEL",
                "private-secret-sentinel",
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr))
            .spawn()
            .expect("spawn public reload daemon");
        let bootstrap = ReloadMcpClient::connect(workspace.path());
        bootstrap.wait_for_tools(
            &extensions
                .iter()
                .map(|extension| extension.tool.clone())
                .collect::<Vec<_>>(),
        );
        let owner_pids = extensions
            .iter()
            .map(|extension| {
                read_pid(&scoped(
                    control.path(),
                    &extension.active_control,
                    "candidate_pid",
                ))
            })
            .collect::<Vec<_>>();
        let active_states = extensions
            .iter()
            .map(|extension| Self::probe_active(&bootstrap, extension, &helper))
            .collect();
        Self {
            workspace,
            control,
            daemon: Some(daemon),
            stderr_path,
            helper,
            extensions,
            active_states,
            owner_pids,
            candidate_controls: Vec::new(),
            release_threads: Vec::new(),
            pause_observed: Mutex::new((None, None)),
        }
    }

    fn create_packages(
        extension_root: &Path,
        helper: &Path,
        sidecars: usize,
        gate_first: bool,
        initial_scenario: Option<CandidateScenario>,
    ) -> Vec<ExtensionFixture> {
        let mut extensions = Vec::with_capacity(sidecars);
        for index in 0..sidecars {
            let name = if index == 0 {
                "test_helper".to_owned()
            } else {
                format!("reloadhelper{index}")
            };
            let active_control = format!("active{index}");
            let active_label = format!("active{index}");
            let directory = extension_root.join(&name);
            fs::create_dir_all(&directory).expect("create extension package");
            let manifest = directory.join("extension.toml");
            let active_gate = if gate_first && index == 0 {
                "invokeTool"
            } else {
                "none"
            };
            let active_reload = if index == 0
                && initial_scenario == Some(CandidateScenario::UnsupportedActiveManifest)
            {
                "unsupported"
            } else {
                "stateless"
            };
            let active_scenario = if index == 0 {
                initial_scenario
                    .map(CandidateScenario::fixture_name)
                    .unwrap_or("normal")
            } else {
                "normal"
            };
            write_manifest(
                &manifest,
                helper,
                &ManifestSpec {
                    package_name: &name,
                    identity: &name,
                    control_id: &active_control,
                    scenario: active_scenario,
                    gate: active_gate,
                    label: &active_label,
                    reload: active_reload,
                    permissions: &baseline_permissions(),
                    secret: None,
                    spawn_descendant: true,
                    subscribe_changed: true,
                },
            );
            extensions.push(ExtensionFixture {
                tool: format!("tower_{name}_echo"),
                name,
                active_control,
                active_label,
                manifest,
                active_gate,
                active_reload,
            });
        }
        extensions
    }

    fn probe_active(
        bootstrap: &ReloadMcpClient,
        extension: &ExtensionFixture,
        helper: &Path,
    ) -> ActiveReloadState {
        write_manifest(
            &extension.manifest,
            helper,
            &ManifestSpec {
                package_name: &extension.name,
                identity: "identityprobe",
                control_id: "identityprobe",
                scenario: "normal",
                gate: "none",
                label: "identityprobe",
                reload: "stateless",
                permissions: &baseline_permissions(),
                secret: None,
                spawn_descendant: false,
                subscribe_changed: false,
            },
        );
        let response = bootstrap
            .call_async(
                "tower_extension_reload",
                json!({"extension":extension.name}),
            )
            .wait()
            .response;
        let build = response["active_build"]
            .as_str()
            .expect("reload probe omitted active build")
            .to_owned();
        let generation = response["active_generation"]
            .as_str()
            .expect("reload probe omitted active generation")
            .to_owned();

        write_manifest(
            &extension.manifest,
            helper,
            &ManifestSpec {
                package_name: &extension.name,
                identity: &extension.name,
                control_id: &extension.active_control,
                scenario: "normal",
                gate: extension.active_gate,
                label: &extension.active_label,
                reload: extension.active_reload,
                permissions: &baseline_permissions(),
                secret: None,
                spawn_descendant: false,
                subscribe_changed: false,
            },
        );
        ActiveReloadState { build, generation }
    }
    pub(crate) fn first_client(&self) -> ReloadMcpClient {
        ReloadMcpClient::connect(self.workspace.path())
    }

    pub(crate) fn second_client(&self) -> ReloadMcpClient {
        ReloadMcpClient::connect(self.workspace.path())
    }

    pub(crate) fn extension_name(&self, index: usize) -> String {
        self.extensions[index].name.clone()
    }

    pub(crate) fn tool_name(&self, index: usize) -> String {
        self.extensions[index].tool.clone()
    }

    pub(crate) fn active_label(&self, index: usize) -> String {
        self.extensions[index].active_label.clone()
    }

    pub(crate) fn owner_process_ids(&self) -> Vec<u32> {
        self.owner_pids.clone()
    }

    pub(crate) fn daemon_process_id(&self) -> u32 {
        self.daemon.as_ref().expect("daemon process is owned").id()
    }

    pub(crate) fn gate_active_calls(&self, extension: &str) {
        let fixture = self.fixture(extension);
        assert_eq!(
            fixture.active_gate, "invokeTool",
            "active helper was not launched with the invoke gate"
        );
        assert!(
            !scoped(
                self.control.path(),
                &fixture.active_control,
                "invoke_tool_release"
            )
            .exists(),
            "active invoke gate was released before the scenario began"
        );
    }

    pub(crate) fn arm_active_crash(&self, extension: &str) {
        let fixture = self.fixture(extension);
        let marker = scoped(
            self.control.path(),
            &fixture.active_control,
            "crash_triggered",
        );
        match fs::remove_file(marker) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("re-arm controlled active crash: {error}"),
        }
    }

    pub(crate) fn prepare_candidate(
        &mut self,
        extension: &str,
        scenario: CandidateScenario,
        private_values: &[&str],
    ) {
        self.prepare_candidate_with_gate(extension, scenario, "none", private_values);
    }

    pub(crate) fn prepare_candidate_with_gate(
        &mut self,
        extension: &str,
        scenario: CandidateScenario,
        gate: &str,
        private_values: &[&str],
    ) {
        let index = self
            .extensions
            .iter()
            .position(|fixture| fixture.name == extension)
            .expect("known extension");
        let fixture = &self.extensions[index];
        let control_id = format!("candidate{index}reload{}", self.candidate_controls.len());
        let identity = if scenario == CandidateScenario::ManifestIdentityChange {
            "otheridentity"
        } else {
            fixture.name.as_str()
        };
        let reload = if scenario == CandidateScenario::ManifestReloadPolicyChange {
            "unsupported"
        } else {
            "stateless"
        };
        let permissions = if scenario == CandidateScenario::ManifestPermissionsChange {
            vec!["read_file", "index_get", "index_put"]
        } else {
            baseline_permissions()
        };
        if scenario == CandidateScenario::StateOwnedTarget {
            fs::write(
                self.control.path().join("state_owned"),
                format!("{extension}\n"),
            )
            .expect("write host-owned state input");
        }
        let label = private_values.get(3).copied().unwrap_or("candidate");
        let secret = private_values.get(2).copied();
        write_manifest(
            &fixture.manifest,
            &self.helper,
            &ManifestSpec {
                package_name: &fixture.name,
                identity,
                control_id: &control_id,
                scenario: scenario.fixture_name(),
                gate,
                label,
                reload,
                permissions: &permissions,
                secret,
                spawn_descendant: true,
                subscribe_changed: scenario != CandidateScenario::EventChange,
            },
        );
        self.candidate_controls.push(control_id.clone());
        if scenario == CandidateScenario::ExitAfterInitialize {
            let control = self.control.path().to_path_buf();
            self.release_threads.push(thread::spawn(move || {
                wait_for_path(&scoped(&control, &control_id, "initialize_completed"));
                fs::write(scoped(&control, &control_id, "exit_release"), [])
                    .expect("release post-initialize exit candidate");
            }));
        }
    }

    pub(crate) fn active_state(&self, extension: &str) -> ActiveReloadState {
        let index = self
            .extensions
            .iter()
            .position(|fixture| fixture.name == extension)
            .expect("known extension");
        self.active_states[index].clone()
    }

    pub(crate) fn wait_for(&self, milestone: ReloadMilestone) {
        match milestone {
            ReloadMilestone::ActiveCallEntered => {
                let fixture = &self.extensions[0];
                wait_for_path(&scoped(
                    self.control.path(),
                    &fixture.active_control,
                    "invoke_tool_entered",
                ));
            }
            ReloadMilestone::CandidateInitialized => {
                let control = self
                    .candidate_controls
                    .last()
                    .expect("candidate was not prepared");
                wait_for_path(&scoped(
                    self.control.path(),
                    control,
                    "initialize_completed",
                ));
            }
            ReloadMilestone::CandidateInitializeEntered => {
                let control = self
                    .candidate_controls
                    .last()
                    .expect("candidate was not prepared");
                wait_for_path(&scoped(self.control.path(), control, "initialize_entered"));
            }
            ReloadMilestone::CandidateEventEntered => {
                let control = self
                    .candidate_controls
                    .last()
                    .expect("candidate was not prepared");
                wait_for_path(&scoped(
                    self.control.path(),
                    control,
                    "deliver_event_entered",
                ));
            }
            ReloadMilestone::AdmissionPaused => {
                self.wait_for_host_milestone("admission_pause_entered");
                self.pause_observed
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .0 = Some(Instant::now());
            }
            ReloadMilestone::AdmissionResumed => {
                self.wait_for_host_milestone("admission_resumed");
                self.pause_observed
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .1 = Some(Instant::now());
            }
        }
    }

    fn wait_for_host_milestone(&self, milestone: &str) {
        let log = self.control.path().join("host_reload.jsonl");
        let extension = &self.extensions[0].name;
        let deadline = Instant::now() + PROCESS_TIMEOUT;
        loop {
            let contents = fs::read_to_string(&log).unwrap_or_default();
            if contents
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|record| {
                    record["milestone"] == milestone && record["extension_id"] == *extension
                })
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "host never emitted {milestone}: {contents}; stderr: {}",
                self.captured_logs()
            );
            thread::yield_now();
        }
    }

    pub(crate) fn release(&self, extension: &str, marker: &str) {
        let fixture = self.fixture(extension);
        let path = scoped(self.control.path(), &fixture.active_control, marker);
        fs::write(&path, []).expect("write causal release");
    }

    pub(crate) fn release_candidate(&self, marker: &str) {
        let control = self
            .candidate_controls
            .last()
            .expect("candidate was not prepared");
        fs::write(scoped(self.control.path(), control, marker), [])
            .expect("write candidate causal release");
    }

    pub(crate) fn active_process_id(&self, extension: &str) -> u32 {
        let fixture = self.fixture(extension);
        read_pid(&scoped(
            self.control.path(),
            &fixture.active_control,
            "candidate_pid",
        ))
    }

    pub(crate) fn active_descendant_process_id(&self, extension: &str) -> u32 {
        let fixture = self.fixture(extension);
        read_pid(&scoped(
            self.control.path(),
            &fixture.active_control,
            "descendant_pid",
        ))
    }

    pub(crate) fn wait_for_workspace_path(&self, path: &str) {
        wait_for_path(&self.workspace.path().join(path));
    }

    pub(crate) fn write_workspace_file(&self, path: &str, content: &str) {
        fs::write(self.workspace.path().join(path), content)
            .expect("write external workspace file");
    }

    pub(crate) fn artifacts(&self) -> Vec<ReloadArtifact> {
        fn visit(path: &Path, output: &mut Vec<ReloadArtifact>) {
            for entry in fs::read_dir(path).expect("read control directory") {
                let entry = entry.expect("control directory entry");
                let path = entry.path();
                if path.is_dir() {
                    visit(&path, output);
                } else {
                    output.push(ReloadArtifact {
                        path: path.clone(),
                        content: fs::read_to_string(path).unwrap_or_default(),
                    });
                }
            }
        }
        let mut artifacts = Vec::new();
        visit(self.control.path(), &mut artifacts);
        artifacts
    }

    pub(crate) fn candidate_process_ids(&self) -> Vec<u32> {
        self.candidate_controls
            .iter()
            .filter_map(|control| self.process_id_for_control(control, "candidate_pid"))
            .filter(|pid| !self.owner_pids.contains(pid))
            .collect()
    }

    pub(crate) fn candidate_descendant_process_ids(&self) -> Vec<u32> {
        self.candidate_controls
            .iter()
            .filter_map(|control| self.process_id_for_control(control, "descendant_pid"))
            .collect()
    }

    pub(crate) fn candidate_process_id(&self, candidate_index: usize) -> u32 {
        self.candidate_process_id_for(candidate_index, "candidate_pid")
    }

    pub(crate) fn candidate_descendant_process_id(&self, candidate_index: usize) -> u32 {
        self.candidate_process_id_for(candidate_index, "descendant_pid")
    }

    fn candidate_process_id_for(&self, candidate_index: usize, marker: &str) -> u32 {
        let control = self
            .candidate_controls
            .get(candidate_index)
            .expect("candidate control index");
        self.process_id_for_control(control, marker)
            .expect("candidate process marker")
    }

    fn process_id_for_control(&self, control: &str, marker: &str) -> Option<u32> {
        fs::read_to_string(scoped(self.control.path(), control, marker))
            .ok()
            .and_then(|value| value.trim().parse().ok())
    }

    pub(crate) fn candidate_invocation_count(&self) -> usize {
        self.candidate_controls
            .iter()
            .filter(|control| scoped(self.control.path(), control, "invoke_tool_entered").exists())
            .count()
    }

    pub(crate) fn admission_pause_duration(&self) -> Duration {
        let observed = self
            .pause_observed
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        observed
            .1
            .expect("admission resume was not observed")
            .saturating_duration_since(observed.0.expect("admission pause was not observed"))
    }

    pub(crate) fn captured_logs(&self) -> String {
        fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    pub(crate) fn assert_process_reaped(&self, process_id: u32) {
        wait_for_pid_exit(process_id);
    }

    pub(crate) fn shutdown_and_assert_all_owners_reaped(mut self) {
        for release in self.release_threads.drain(..) {
            release.join().expect("candidate release worker joins");
        }
        let mut connection = UnixStream::connect(socket_path(self.workspace.path()))
            .expect("connect daemon control socket");
        connection
            .write_all(Handshake::new(ClientRole::Control).to_line().as_bytes())
            .expect("send control handshake");
        writeln!(
            connection,
            "{}",
            serde_json::to_string(&ControlRequest::Shutdown)
                .expect("serialize shutdown control request")
        )
        .expect("send shutdown request");
        let mut response = String::new();
        BufReader::new(connection)
            .read_line(&mut response)
            .expect("read shutdown response");
        assert!(
            matches!(
                serde_json::from_str::<ControlResponse>(&response)
                    .expect("parse shutdown response"),
                ControlResponse::Ok
            ),
            "daemon rejected shutdown: {response}"
        );
        let mut daemon = self.daemon.take().expect("daemon process is owned");
        let deadline = Instant::now() + PROCESS_TIMEOUT;
        loop {
            if let Some(status) = daemon.try_wait().expect("poll daemon") {
                assert!(
                    status.success(),
                    "daemon shutdown failed: {status}; stderr: {}",
                    self.captured_logs()
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "daemon did not stop; stderr: {}",
                self.captured_logs()
            );
            thread::yield_now();
        }
        for pid in self
            .owner_pids
            .iter()
            .copied()
            .chain(self.candidate_process_ids())
        {
            wait_for_pid_exit(pid);
        }
    }

    pub(crate) fn shutdown_during_reload(
        mut self,
        reload: PendingReloadCall,
    ) -> (Value, Vec<ReloadArtifact>, String) {
        let candidate_pids = self.candidate_process_ids();
        let descendant_pids = self.candidate_descendant_process_ids();
        assert!(
            !candidate_pids.is_empty(),
            "candidate process was not observed"
        );
        assert!(
            !descendant_pids.is_empty(),
            "candidate descendant was not observed"
        );

        let mut connection = UnixStream::connect(socket_path(self.workspace.path()))
            .expect("connect daemon control socket");
        connection
            .write_all(Handshake::new(ClientRole::Control).to_line().as_bytes())
            .expect("send control handshake");
        writeln!(
            connection,
            "{}",
            serde_json::to_string(&ControlRequest::Shutdown)
                .expect("serialize shutdown control request")
        )
        .expect("send shutdown request");
        let mut response = String::new();
        BufReader::new(connection)
            .read_line(&mut response)
            .expect("read shutdown response");
        assert!(
            matches!(
                serde_json::from_str::<ControlResponse>(&response)
                    .expect("parse shutdown response"),
                ControlResponse::Ok
            ),
            "daemon rejected shutdown: {response}"
        );

        let reload_response = wait_for_reap_before_completion(
            &candidate_pids,
            &descendant_pids,
            reload.request_id,
            &reload.response,
        );
        assert!(
            WorkspaceDaemonOwner::acquire(self.workspace.path()).is_err(),
            "workspace ownership was released before the daemon joined"
        );

        let mut daemon = self.daemon.take().expect("daemon process is owned");
        let deadline = Instant::now() + PROCESS_TIMEOUT;
        loop {
            if let Some(status) = daemon.try_wait().expect("poll daemon") {
                assert!(
                    status.success(),
                    "daemon shutdown failed: {status}; stderr: {}",
                    self.captured_logs()
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "daemon did not join client connections; stderr: {}",
                self.captured_logs()
            );
            thread::yield_now();
        }
        WorkspaceDaemonOwner::acquire(self.workspace.path())
            .expect("workspace ownership is reacquirable after daemon release");
        for pid in self.owner_pids.iter().copied() {
            wait_for_pid_exit(pid);
        }

        let artifacts = self.artifacts();
        let logs = self.captured_logs();
        (reload_response, artifacts, logs)
    }

    fn fixture(&self, extension: &str) -> &ExtensionFixture {
        self.extensions
            .iter()
            .find(|fixture| fixture.name == extension)
            .expect("known extension")
    }
}

impl Drop for ReloadProcessHarness {
    fn drop(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
    }
}

struct ManifestSpec<'a> {
    package_name: &'a str,
    identity: &'a str,
    control_id: &'a str,
    scenario: &'a str,
    gate: &'a str,
    label: &'a str,
    reload: &'a str,
    permissions: &'a [&'a str],
    secret: Option<&'a str>,
    spawn_descendant: bool,
    subscribe_changed: bool,
}

fn write_manifest(manifest: &Path, helper: &Path, spec: &ManifestSpec<'_>) {
    let mut command = Vec::new();
    if let Some(secret) = spec.secret {
        command.push("/usr/bin/env".to_owned());
        command.push(format!("TOWER_TEST_HELPER_SECRET_SENTINEL={secret}"));
        command.push(helper.display().to_string());
    } else {
        command.push(helper.display().to_string());
    }
    command.extend([
        "--scenario".to_owned(),
        spec.scenario.to_owned(),
        "--gate".to_owned(),
        spec.gate.to_owned(),
        "--label".to_owned(),
        spec.label.to_owned(),
        "--control-id".to_owned(),
        spec.control_id.to_owned(),
        "--spawn-descendant".to_owned(),
        spec.spawn_descendant.to_string(),
    ]);
    let command = command
        .iter()
        .map(|part| format!("{part:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    let permissions = spec
        .permissions
        .iter()
        .map(|permission| format!("{permission:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    let subscriptions = if spec.subscribe_changed {
        "\"event/fileIndexed\", \"event/fileChanged\""
    } else {
        "\"event/fileIndexed\""
    };
    let write_result = fs::write(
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
subscribe = [{subscriptions}]

[capabilities]
required = [{permissions}]
"#,
            spec.identity, spec.reload,
        ),
    );
    assert!(
        write_result.is_ok(),
        "write {} manifest {}: {}",
        spec.package_name,
        manifest.display(),
        write_result.expect_err("failed manifest write supplies an error")
    );
}

fn baseline_permissions() -> Vec<&'static str> {
    vec!["read_file", "index_get", "index_put", "log"]
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates directory")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn scoped(control_root: &Path, control_id: &str, marker: &str) -> PathBuf {
    control_root.join(control_id).join(marker)
}

fn wait_for_path(path: &Path) {
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    while !path.exists() {
        if Instant::now() >= deadline {
            let scope = path.parent().expect("marker scope");
            let entries = fs::read_dir(scope)
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .map(|entry| entry.file_name())
                .collect::<Vec<_>>();
            let daemon_stderr = scope
                .parent()
                .and_then(|root| fs::read_to_string(root.join("daemon.stderr")).ok())
                .unwrap_or_default();
            assert!(
                Instant::now() < deadline,
                "causal fixture marker was not published: {}; scope entries: {entries:?}; daemon stderr: {daemon_stderr}",
                path.display()
            );
        }
        thread::yield_now();
    }
}

fn read_pid(path: &Path) -> u32 {
    wait_for_path(path);
    fs::read_to_string(path)
        .expect("read process marker")
        .trim()
        .parse()
        .expect("numeric process marker")
}

fn wait_for_pid_exit(pid: u32) {
    let proc_path = PathBuf::from(format!("/proc/{pid}"));
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        if !proc_path.exists() {
            return;
        }
        assert!(Instant::now() < deadline, "process {pid} was not reaped");
        thread::yield_now();
    }
}

fn wait_for_reap_before_completion(
    candidate_pids: &[u32],
    descendant_pids: &[u32],
    request_id: u64,
    response: &Receiver<Value>,
) -> Value {
    let pids = candidate_pids
        .iter()
        .chain(descendant_pids)
        .copied()
        .collect::<Vec<_>>();
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        match response.try_recv() {
            Ok(frame) => {
                let unreaped = pids
                    .iter()
                    .copied()
                    .filter(|pid| PathBuf::from(format!("/proc/{pid}")).exists())
                    .collect::<Vec<_>>();
                assert!(
                    unreaped.is_empty(),
                    "reload request {request_id} completed before candidate/descendant reap: \
                     {frame}; unreaped pids: {unreaped:?}"
                );
                assert_single_completion(request_id, response);
                return frame;
            }
            Err(TryRecvError::Disconnected) => {
                panic!("reload request {request_id} disconnected before candidate/descendant reap")
            }
            Err(TryRecvError::Empty) => {
                let all_reaped = pids
                    .iter()
                    .all(|pid| !PathBuf::from(format!("/proc/{pid}")).exists());
                if all_reaped {
                    let frame = response
                        .recv_timeout(PROCESS_TIMEOUT)
                        .unwrap_or_else(|error| {
                            panic!(
                                "reload request {request_id} produced no response after \
                             candidate/descendant reap: {error}"
                            )
                        });
                    assert_single_completion(request_id, response);
                    return frame;
                }
                assert!(
                    Instant::now() < deadline,
                    "candidate/descendant processes were not reaped before reload completion"
                );
                thread::yield_now();
            }
        }
    }
}
