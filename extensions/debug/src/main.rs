#![forbid(unsafe_code)]

pub mod dap;
pub mod eval_at;
pub mod origin;
pub mod process;
mod protocol;
pub mod rr;
pub mod session;
pub mod tools;
pub mod traces;
pub mod types;

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dap::{DapClient, DapError, DapEvent, DapResponse, DapTransport, read_frame, write_frame};
use extension_protocol::{
    HostCall, InitParams, InitResult, PROTOCOL_VERSION, ProtocolError, Response,
};
use extension_sidecar_harness::jsonrpc::HarnessError;
use extension_sidecar_harness::{
    HostCallIdAllocator, QueuedFrame, frame_from_envelope, host_call, send_error, send_response,
};
use protocol::{
    DebugInitializeConfig, debug_not_initialized_result, debug_tool_declarations,
    debug_tool_unavailable_result,
};
use rr::RrRuntime;
use serde_json::{Map, Value, json};
use session::{DebugAdapterFactory, DebugAdapterSession, LaunchRequest, SessionManager};
use traces::{TracePolicy, TraceStore};
use types::{
    DebugBreakpoint, DebugRuntimeError, DebugScope, DebugSessionState, DebugStackFrame, DebugStop,
    DebugThread, DebugVariable, RuntimeFailure,
};

fn main() {
    serve_debug();
}

fn uses_fixture_adapter(config: &DebugInitializeConfig) -> bool {
    config
        .languages
        .values()
        .any(|adapter| adapter.adapter_type == "fixture")
}

fn serve_debug() {
    let out = Arc::new(Mutex::new(io::stdout()));
    let mut lines = BufReader::new(io::stdin()).lines();
    let mut queued = VecDeque::new();
    let mut host_call_ids = HostCallIdAllocator::new(10_000);
    let mut config: Option<DebugInitializeConfig> = None;
    let mut initialized = false;
    let mut sessions: Option<SessionManager> = None;
    let mut rr_runtime: Option<RrRuntime> = None;

    while let Some(frame) = next_frame(&mut lines, &mut queued) {
        match frame {
            QueuedFrame::InvalidRequest { .. } => {}
            QueuedFrame::Notification { .. } => {}
            QueuedFrame::Request { id, method, params } => match method.as_str() {
                "initialize" => {
                    handle_initialize(
                        &out,
                        &id,
                        params,
                        &mut config,
                        &mut sessions,
                        &mut rr_runtime,
                        &mut initialized,
                    );
                }
                "invokeTool" => {
                    let mut io = DebugProtocolIo {
                        out: &out,
                        lines: &mut lines,
                        host_call_ids: &mut host_call_ids,
                        queued: &mut queued,
                    };
                    handle_invoke_tool(
                        &mut io,
                        &id,
                        params,
                        config.as_ref(),
                        sessions.as_ref(),
                        rr_runtime.as_mut(),
                        initialized,
                    );
                }
                "deliverEvent" => {
                    let _ = send_response(&out, &id, &Response::Ack);
                }
                "shutdown" => {
                    if let Some(sessions) = sessions.as_ref() {
                        sessions.shutdown_all();
                    }
                    let _ = send_response(&out, &id, &Response::Ack);
                    if let Ok(mut out) = out.lock() {
                        let _ = out.flush();
                    }
                    break;
                }
                other => {
                    let _ = send_error(&out, &id, -32601, &format!("unknown method: {other}"));
                }
            },
        }
    }
}

fn next_frame<R>(lines: &mut R, queued: &mut VecDeque<QueuedFrame>) -> Option<QueuedFrame>
where
    R: Iterator<Item = Result<String, io::Error>>,
{
    if let Some(frame) = queued.pop_front() {
        return Some(frame);
    }

    loop {
        let line = match lines.next()? {
            Ok(line) => line,
            Err(_) => return None,
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let envelope: Value = match serde_json::from_str(line) {
            Ok(envelope) => envelope,
            Err(_) => continue,
        };
        let has_method = envelope.get("method").is_some();
        let is_response =
            !has_method && (envelope.get("result").is_some() || envelope.get("error").is_some());
        if is_response {
            continue;
        }
        if let Some(frame) = frame_from_envelope(envelope) {
            return Some(frame);
        }
    }
}

fn handle_initialize(
    out: &Arc<Mutex<impl Write>>,
    id: &Option<Value>,
    params: Value,
    config: &mut Option<DebugInitializeConfig>,
    sessions: &mut Option<SessionManager>,
    rr_runtime: &mut Option<RrRuntime>,
    initialized: &mut bool,
) {
    let init_params: InitParams = match serde_json::from_value(params) {
        Ok(params) => params,
        Err(error) => {
            let _ = send_error(out, id, -32602, &format!("bad InitParams: {error}"));
            return;
        }
    };

    if init_params.protocol_version != PROTOCOL_VERSION {
        let _ = send_error(
            out,
            id,
            -32600,
            &format!(
                "protocol version mismatch: host={} extension={}",
                init_params.protocol_version, PROTOCOL_VERSION
            ),
        );
        return;
    }

    match DebugInitializeConfig::from_init_payload(init_params.extension_config) {
        Ok(parsed_config) => {
            let parsed_traces = match parsed_config
                .as_ref()
                .and_then(|config| config.record.as_ref())
                .map(TracePolicy::from_record_config)
                .transpose()
            {
                Ok(Some(policy)) => match TraceStore::open(policy) {
                    Ok(store) => Some(store),
                    Err(error) => {
                        let _ = send_error(out, id, -32602, &error.to_string());
                        return;
                    }
                },
                Ok(None) => None,
                Err(error) => {
                    let _ = send_error(out, id, -32602, &error.to_string());
                    return;
                }
            };
            *sessions = parsed_config.clone().map(|config| {
                SessionManager::new(config.clone(), Arc::new(RealDebugAdapterFactory { config }))
            });
            *rr_runtime = parsed_traces.map(|store| {
                if parsed_config.as_ref().is_some_and(uses_fixture_adapter) {
                    RrRuntime::new_fixture(store)
                } else {
                    RrRuntime::new(store)
                }
            });
            *config = parsed_config;
            *initialized = true;
            let result = InitResult {
                tools: debug_tool_declarations(config.as_ref()),
                events: Vec::new(),
                capabilities: Vec::new(),
            };
            let _ = send_response(out, id, &Response::Initialized(result));
        }
        Err(error) => {
            let _ = send_error(out, id, error.jsonrpc_code(), &error.jsonrpc_message());
        }
    }
}

fn handle_invoke_tool(
    io: &mut DebugProtocolIo<'_, impl Iterator<Item = Result<String, io::Error>>, impl Write>,
    id: &Option<Value>,
    params: Value,
    config: Option<&DebugInitializeConfig>,
    sessions: Option<&SessionManager>,
    rr_runtime: Option<&mut RrRuntime>,
    initialized: bool,
) {
    let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let tool_params = params.get("params").cloned().unwrap_or(Value::Null);

    if !initialized {
        let _ = send_response(
            io.out,
            id,
            &Response::ToolResult(debug_not_initialized_result()),
        );
        return;
    }

    let declared = debug_tool_declarations(config);
    if declared.iter().all(|tool| tool.name != tool_name) {
        let _ = send_response(
            io.out,
            id,
            &Response::Error(ProtocolError {
                code: -32601,
                message: format!("unknown tool: {tool_name}"),
                data: None,
            }),
        );
        return;
    }

    let _ = debug_host_call(
        io.out,
        io.lines,
        io.host_call_ids,
        "log",
        &HostCall::Log {
            level: "debug".to_owned(),
            msg: format!("debug tool {tool_name} entered dispatch"),
        },
        io.queued,
    );

    let result = if let Some(rr_runtime) = rr_runtime
        && is_rr_tool(tool_name)
    {
        dispatch_rr_tool(tool_name, tool_params, sessions, rr_runtime)
    } else {
        sessions
            .map(|sessions| dispatch_debug_tool(tool_name, tool_params, sessions))
            .unwrap_or_else(|| Ok(debug_tool_unavailable_result(tool_name)))
    };

    match result {
        Ok(result) => {
            let _ = send_response(io.out, id, &Response::ToolResult(result));
        }
        Err(error) => {
            let code = serde_json::to_value(&error.code)
                .ok()
                .and_then(|value| value.as_i64())
                .and_then(|code| i32::try_from(code).ok())
                .unwrap_or(-32603);
            let _ = send_error(io.out, id, code, &error.message);
        }
    }
}

fn is_rr_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "record" | "replay" | "traces" | "delete_trace" | "find_origin" | "record_and_find_origin"
    )
}

fn dispatch_rr_tool(
    tool_name: &str,
    params: Value,
    sessions: Option<&SessionManager>,
    rr_runtime: &mut RrRuntime,
) -> Result<Value, protocol::DebugToolError> {
    match tool_name {
        "record" => tools::tower_debug_record(params, rr_runtime),
        "replay" => sessions
            .map(|sessions| tools::tower_debug_replay(params, sessions, rr_runtime))
            .unwrap_or_else(|| Ok(debug_tool_unavailable_result(tool_name))),
        "traces" => tools::tower_debug_traces(params, rr_runtime),
        "delete_trace" => tools::tower_debug_delete_trace(params, rr_runtime),
        "find_origin" => sessions
            .map(|sessions| tools::tower_debug_find_origin(params, sessions, rr_runtime))
            .unwrap_or_else(|| Ok(debug_tool_unavailable_result(tool_name))),
        "record_and_find_origin" => sessions
            .map(|sessions| tools::tower_debug_record_and_find_origin(params, sessions, rr_runtime))
            .unwrap_or_else(|| Ok(debug_tool_unavailable_result(tool_name))),
        _ => Ok(debug_tool_unavailable_result(tool_name)),
    }
}

fn dispatch_debug_tool(
    tool_name: &str,
    params: Value,
    sessions: &SessionManager,
) -> Result<Value, protocol::DebugToolError> {
    match tool_name {
        "launch" => tools::tower_debug_launch(params, sessions),
        "set_breakpoints" => tools::tower_debug_set_breakpoints(params, sessions),
        "continue" => tools::tower_debug_continue(params, sessions),
        "step" => tools::tower_debug_step(params, sessions),
        "pause" => tools::tower_debug_pause(params, sessions),
        "reverse_continue" => tools::tower_debug_reverse_continue(params, sessions),
        "step_back" => tools::tower_debug_step_back(params, sessions),
        "watchpoint" => tools::tower_debug_watchpoint(params, sessions),
        "threads" => tools::tower_debug_threads(params, sessions),
        "stack" => tools::tower_debug_stack(params, sessions),
        "variables" => tools::tower_debug_variables(params, sessions),
        "evaluate" => tools::tower_debug_evaluate(params, sessions),
        "eval_at" => tools::tower_debug_eval_at(params, sessions),
        "terminate" => tools::tower_debug_terminate(params, sessions),
        "disconnect" => tools::tower_debug_disconnect(params, sessions),
        "sessions" => tools::tower_debug_sessions(params, sessions),
        _ => Ok(debug_tool_unavailable_result(tool_name)),
    }
}

struct RealDebugAdapterFactory {
    config: DebugInitializeConfig,
}

impl DebugAdapterFactory for RealDebugAdapterFactory {
    fn start(
        &self,
        request: &LaunchRequest,
    ) -> Result<Box<dyn DebugAdapterSession>, DebugRuntimeError> {
        self.spawn(request, false)
    }

    fn start_replay(
        &self,
        request: &LaunchRequest,
    ) -> Result<Box<dyn DebugAdapterSession>, DebugRuntimeError> {
        self.spawn(request, true)
    }
}

impl RealDebugAdapterFactory {
    fn spawn(
        &self,
        request: &LaunchRequest,
        replay: bool,
    ) -> Result<Box<dyn DebugAdapterSession>, DebugRuntimeError> {
        let adapter_config = self
            .config
            .languages
            .get(&request.language)
            .ok_or_else(|| {
                DebugRuntimeError::LaunchFailed(format!(
                    "no debug adapter configured for language {}",
                    request.language
                ))
            })?;
        let rr_gdb = replay && adapter_config.adapter_type == "gdb";
        let (program, args) = if rr_gdb {
            (&request.program, &request.args)
        } else {
            (&adapter_config.command, &adapter_config.args)
        };
        let transport = ProcessDapTransport::spawn(program, args).map_err(|error| {
            DebugRuntimeError::LaunchFailed(format!(
                "failed to start debug adapter for language {}: {error}",
                request.language
            ))
        })?;
        Ok(Box::new(ProcessDebugAdapterSession {
            adapter_type: adapter_config.adapter_type.clone(),
            launch_defaults: adapter_config.launch.clone(),
            client: DapClient::new(Box::new(transport)),
            pending_gdb_launch: None,
            rr_gdb,
            stopped_thread_id: Some(1),
            next_output_sequence: 1,
        }))
    }
}

struct ProcessDapTransport {
    stdin: ChildStdin,
    frames: Receiver<Result<Option<Value>, DapError>>,
    child: Child,
}

impl ProcessDapTransport {
    fn spawn(program: &str, args: &[String]) -> Result<Self, io::Error> {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }

        let mut child = command.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("debug adapter stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("debug adapter stdout unavailable"))?;
        let (sender, frames) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_frame(&mut reader) {
                    Ok(Some(frame)) => {
                        if sender.send(Ok(Some(frame))).is_err() {
                            break;
                        }
                    }
                    Ok(None) => {
                        let _ = sender.send(Ok(None));
                        break;
                    }
                    Err(error) => {
                        let _ = sender.send(Err(error));
                        break;
                    }
                }
            }
        });

        Ok(Self {
            stdin,
            frames,
            child,
        })
    }
}

impl DapTransport for ProcessDapTransport {
    fn send(&mut self, message: &Value) -> Result<(), DapError> {
        write_frame(&mut self.stdin, message)
    }

    fn recv(&mut self, timeout: Option<Duration>) -> Result<Option<Value>, DapError> {
        match timeout {
            Some(timeout) => self
                .frames
                .recv_timeout(timeout)
                .map_err(|error| match error {
                    mpsc::RecvTimeoutError::Timeout => DapError::Timeout {
                        command: "recv".to_owned(),
                        budget_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                    },
                    mpsc::RecvTimeoutError::Disconnected => DapError::AdapterExited,
                })?,
            None => self.frames.recv().map_err(|_| DapError::AdapterExited)?,
        }
    }
}

impl Drop for ProcessDapTransport {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            terminate_child(&mut self.child);
            let _ = self.child.wait();
        }
    }
}

struct ProcessDebugAdapterSession {
    adapter_type: String,
    launch_defaults: Map<String, Value>,
    client: DapClient,
    pending_gdb_launch: Option<(u64, bool)>,
    rr_gdb: bool,
    stopped_thread_id: Option<u64>,
    next_output_sequence: u64,
}

impl DebugAdapterSession for ProcessDebugAdapterSession {
    fn initialize(&mut self, timeout: Option<Duration>) -> Result<(), DebugRuntimeError> {
        let response = self.client.request(
            "initialize",
            json!({
                "adapterID": self.adapter_type,
                "pathFormat": "path",
                "linesStartAt1": true,
                "columnsStartAt1": true
            }),
            timeout,
        )?;
        ensure_success(response)
    }

    fn launch(
        &mut self,
        request: &LaunchRequest,
        timeout: Option<Duration>,
    ) -> Result<(), DebugRuntimeError> {
        // rr has already connected GDB to its remote target before DAP initialize.
        if self.rr_gdb {
            return Ok(());
        }
        let mut arguments = self.launch_defaults.clone();
        arguments.insert("program".to_owned(), Value::String(request.program.clone()));
        if let Some(cwd) = &request.cwd {
            arguments.insert("cwd".to_owned(), Value::String(cwd.clone()));
        }
        if !request.args.is_empty() {
            arguments.insert(
                "args".to_owned(),
                Value::Array(request.args.iter().cloned().map(Value::String).collect()),
            );
        }
        if !request.env.is_empty() {
            arguments.insert(
                "env".to_owned(),
                serde_json::to_value(&request.env).map_err(|error| {
                    DebugRuntimeError::LaunchFailed(format!(
                        "failed to serialize debug launch env: {error}"
                    ))
                })?,
            );
        }
        for (key, value) in &request.launch_overrides {
            arguments.insert(key.clone(), value.clone());
        }

        if self.adapter_type == "gdb" {
            // GDB acknowledges launch only after configurationDone. Tower opens
            // interactive sessions stopped, so request an entry stop by default.
            let stop_on_entry =
                arguments.entry("stopOnEntry").or_insert(Value::Bool(true)) == &Value::Bool(true);
            self.wait_for_launch_event(&["initialized"], timeout)?;
            let seq = self
                .client
                .send_request("launch", Value::Object(arguments))?;
            self.pending_gdb_launch = Some((seq, stop_on_entry));
            return Ok(());
        }

        let response = self
            .client
            .request("launch", Value::Object(arguments), timeout)?;
        ensure_success(response)
    }

    fn set_breakpoints(
        &mut self,
        breakpoints: &[DebugBreakpoint],
        timeout: Option<Duration>,
    ) -> Result<Vec<DebugBreakpoint>, DebugRuntimeError> {
        let budget = session::OperationBudget::from_remaining(timeout)?;
        if breakpoints.is_empty() {
            let response = self
                .client
                .request("configurationDone", json!({}), budget.remaining())
                .map_err(|error| budget.map_error(error.into()))?;
            ensure_success(response)?;
            return Ok(Vec::new());
        }

        let mut by_source: BTreeMap<String, Vec<&DebugBreakpoint>> = BTreeMap::new();
        for breakpoint in breakpoints {
            by_source
                .entry(breakpoint.path.clone())
                .or_default()
                .push(breakpoint);
        }

        let mut verified = Vec::new();
        for (path, source_breakpoints) in by_source {
            let dap_breakpoints: Vec<Value> = source_breakpoints
                .iter()
                .map(|breakpoint| {
                    json!({
                        "line": breakpoint.line,
                        "condition": breakpoint.condition,
                        "hitCondition": breakpoint.hit_condition
                    })
                })
                .collect();
            let response = self
                .client
                .request(
                    "setBreakpoints",
                    json!({
                        "source": { "path": path },
                        "breakpoints": dap_breakpoints
                    }),
                    budget.remaining(),
                )
                .map_err(|error| budget.map_error(error.into()))?;
            ensure_success(response.clone())?;
            let response_breakpoints = response
                .body
                .get("breakpoints")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for (index, breakpoint) in source_breakpoints.into_iter().enumerate() {
                let response_breakpoint = response_breakpoints.get(index).unwrap_or(&Value::Null);
                verified.push(DebugBreakpoint {
                    path: response_breakpoint
                        .pointer("/source/path")
                        .and_then(Value::as_str)
                        .unwrap_or(&breakpoint.path)
                        .to_owned(),
                    line: response_breakpoint
                        .get("line")
                        .and_then(Value::as_u64)
                        .unwrap_or(breakpoint.line),
                    condition: breakpoint.condition.clone(),
                    hit_condition: breakpoint.hit_condition.clone(),
                    verified: response_breakpoint
                        .get("verified")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                    verified_id: response_breakpoint.get("id").and_then(Value::as_u64),
                });
            }
        }
        Ok(verified)
    }

    fn initial_stop(
        &mut self,
        timeout: Option<Duration>,
    ) -> Result<Option<DebugStop>, DebugRuntimeError> {
        let budget = session::OperationBudget::from_remaining(timeout)?;
        let pending = self.pending_gdb_launch.take();
        if let Some((seq, _)) = pending {
            ensure_success(
                self.client
                    .finish_request("launch", seq, budget.remaining())?,
            )?;
        }
        let events = ["stopped", "exited", "terminated"];
        let event = if self.rr_gdb || pending.is_some_and(|(_, stop_on_entry)| stop_on_entry) {
            Some(self.wait_for_launch_event(&events, budget.remaining())?)
        } else {
            self.client.take_pending_event(&events)
        };
        if let Some(event) = event {
            let mut stop = self.decode_stop_event(event);
            if let Some(thread) = stop.thread_id {
                match self.stack(thread, budget.remaining()) {
                    Ok(frames) => stop.top_frame = frames.into_iter().next(),
                    Err(error @ DebugRuntimeError::DebugTimeout { .. }) => return Err(error),
                    Err(_) => {}
                }
            }
            return Ok(Some(stop));
        }

        let stop = if pending.is_some() {
            None
        } else {
            session::initial_stack_stop(self, budget.remaining())?
        };
        self.stopped_thread_id = stop.as_ref().and_then(|stop| stop.thread_id);
        Ok(stop)
    }

    fn continue_session(
        &mut self,
        timeout: Option<Duration>,
    ) -> Result<DebugStop, DebugRuntimeError> {
        if let Some(thread_id) = self.stopped_thread_id {
            self.resume("continue", json!({"threadId": thread_id}), timeout)
        } else {
            // GDB was launched running. The next stop or exit can arrive before
            // the caller issues continue, so consume it without resuming again.
            let budget = session::OperationBudget::from_remaining(timeout)?;
            self.wait_after_resume("continue", timeout, &budget)
        }
    }

    fn step(
        &mut self,
        thread_id: Option<u64>,
        timeout: Option<Duration>,
    ) -> Result<DebugStop, DebugRuntimeError> {
        self.resume(
            "next",
            json!({ "threadId": thread_id.or(self.stopped_thread_id).unwrap_or(1) }),
            timeout,
        )
    }

    fn pause(
        &mut self,
        thread_id: Option<u64>,
        timeout: Option<Duration>,
    ) -> Result<DebugStop, DebugRuntimeError> {
        self.resume(
            "pause",
            json!({ "threadId": thread_id.or(self.stopped_thread_id).unwrap_or(1) }),
            timeout,
        )
    }

    fn threads(
        &mut self,
        timeout: Option<Duration>,
    ) -> Result<Vec<DebugThread>, DebugRuntimeError> {
        let response = self.client.request("threads", json!({}), timeout)?;
        ensure_success(response.clone())?;
        Ok(response
            .body
            .get("threads")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|thread| {
                Some(DebugThread {
                    id: thread.get("id")?.as_u64()?,
                    name: thread.get("name")?.as_str()?.to_owned(),
                })
            })
            .collect())
    }

    fn stack(
        &mut self,
        thread_id: u64,
        timeout: Option<Duration>,
    ) -> Result<Vec<DebugStackFrame>, DebugRuntimeError> {
        let response =
            self.client
                .request("stackTrace", json!({ "threadId": thread_id }), timeout)?;
        ensure_success(response.clone())?;
        Ok(response
            .body
            .get("stackFrames")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(stack_frame_from_value)
            .collect())
    }

    fn scopes(
        &mut self,
        frame_id: u64,
        timeout: Option<Duration>,
    ) -> Result<Vec<DebugScope>, DebugRuntimeError> {
        let response = self
            .client
            .request("scopes", json!({ "frameId": frame_id }), timeout)?;
        ensure_success(response.clone())?;
        Ok(response
            .body
            .get("scopes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|scope| {
                Some(DebugScope {
                    name: scope.get("name")?.as_str()?.to_owned(),
                    variables_reference: scope.get("variablesReference")?.as_u64()?,
                    expensive: scope
                        .get("expensive")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                })
            })
            .collect())
    }

    fn variables(
        &mut self,
        variables_reference: u64,
        timeout: Option<Duration>,
    ) -> Result<Vec<DebugVariable>, DebugRuntimeError> {
        let response = self.client.request(
            "variables",
            json!({ "variablesReference": variables_reference }),
            timeout,
        )?;
        ensure_success(response.clone())?;
        Ok(response
            .body
            .get("variables")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(variable_from_value)
            .collect())
    }

    fn evaluate(
        &mut self,
        frame_id: u64,
        expression: &str,
        timeout: Option<Duration>,
    ) -> Result<DebugVariable, DebugRuntimeError> {
        let response = self.client.request(
            "evaluate",
            json!({ "frameId": frame_id, "expression": expression }),
            timeout,
        )?;
        ensure_success(response.clone())?;
        let body = &response.body;
        let evaluated = body
            .get("result")
            .and_then(Value::as_str)
            .map(|value| DebugVariable {
                name: expression.to_owned(),
                value: value.to_owned(),
                r#type: body.get("type").and_then(Value::as_str).map(str::to_owned),
                variables_reference: body
                    .get("variablesReference")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            });
        evaluated
            .or_else(|| variable_from_value(body))
            .ok_or_else(|| {
                DebugRuntimeError::LaunchFailed(
                    "debug adapter returned malformed evaluate result".into(),
                )
            })
    }

    fn reverse_continue(
        &mut self,
        thread_id: Option<u64>,
        timeout: Option<Duration>,
    ) -> Result<DebugStop, DebugRuntimeError> {
        if self.rr_gdb {
            return self.reverse_gdb("reverse-continue", "reverse_continue", thread_id, timeout);
        }
        self.resume(
            "reverseContinue",
            json!({ "threadId": thread_id.unwrap_or(1) }),
            timeout,
        )
    }

    fn step_back(
        &mut self,
        thread_id: Option<u64>,
        granularity: session::StepBackGranularity,
        timeout: Option<Duration>,
    ) -> Result<DebugStop, DebugRuntimeError> {
        if self.rr_gdb {
            let command = match granularity {
                session::StepBackGranularity::Line => "reverse-step",
                session::StepBackGranularity::Instruction => "reverse-stepi",
                session::StepBackGranularity::Over => "reverse-next",
            };
            return self.reverse_gdb(command, "step_back", thread_id, timeout);
        }
        self.resume(
            "stepBack",
            json!({
                "threadId": thread_id.unwrap_or(1),
                "granularity": granularity
            }),
            timeout,
        )
    }

    fn set_watchpoint(
        &mut self,
        watchpoint: session::WatchpointSpec,
        timeout: Option<Duration>,
    ) -> Result<session::WatchpointResult, DebugRuntimeError> {
        let response = self.client.request(
            "setDataBreakpoints",
            json!({
                "breakpoints": [{
                    "dataId": watchpoint.expression.as_deref().or(watchpoint.address.as_deref()).unwrap_or("watchpoint"),
                    "accessType": watchpoint.kind,
                    "enabled": watchpoint.enabled
                }]
            }),
            timeout,
        )?;
        ensure_success(response.clone())?;
        let breakpoint = response
            .body
            .get("breakpoints")
            .and_then(Value::as_array)
            .and_then(|breakpoints| breakpoints.first())
            .cloned()
            .unwrap_or(Value::Null);
        Ok(session::WatchpointResult {
            watchpoint_id: breakpoint
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("watch-1")
                .to_owned(),
            expression: watchpoint.expression,
            address: watchpoint.address,
            kind: watchpoint.kind,
            enabled: watchpoint.enabled,
            verified: breakpoint
                .get("verified")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        })
    }

    fn seek_replay(
        &mut self,
        target: session::ReplaySeekTarget,
        timeout: Option<Duration>,
    ) -> Result<DebugStop, DebugRuntimeError> {
        let target = serde_json::to_value(target).map_err(|error| {
            DebugRuntimeError::LaunchFailed(format!(
                "failed to serialize replay seek target: {error}"
            ))
        })?;
        self.resume("seekReplay", target, timeout)
    }

    fn terminate(&mut self, timeout: Duration) -> Result<(), DebugRuntimeError> {
        if self.adapter_type == "gdb" {
            // Disconnect also succeeds when the inferior has already exited.
            return self.disconnect(timeout);
        }
        let response = self.client.request("terminate", json!({}), timeout)?;
        ensure_success(response)
    }

    fn disconnect(&mut self, timeout: Duration) -> Result<(), DebugRuntimeError> {
        let response = self.client.request("disconnect", json!({}), timeout)?;
        ensure_success(response)
    }
}

impl ProcessDebugAdapterSession {
    // GDB exposes reverse execution for remote rr targets through the DAP REPL.
    fn reverse_gdb(
        &mut self,
        command: &str,
        operation: &str,
        thread_id: Option<u64>,
        timeout: Option<Duration>,
    ) -> Result<DebugStop, DebugRuntimeError> {
        let budget = session::OperationBudget::from_remaining(timeout)?;
        let mut arguments = json!({"context": "repl", "expression": format!("{command} &")});
        if let Some(thread) = thread_id {
            let frame = self
                .stack(thread, budget.remaining())?
                .into_iter()
                .next()
                .ok_or_else(|| {
                    DebugRuntimeError::NotStopped("no frame for the requested thread".into())
                })?;
            arguments["frameId"] = json!(frame.id);
        }
        let response = self
            .client
            .request("evaluate", arguments, budget.remaining())?;
        ensure_success(response)?;
        self.stopped_thread_id = None;
        self.wait_after_resume(operation, timeout, &budget)
    }

    fn wait_for_launch_event(
        &mut self,
        events: &[&str],
        timeout: Option<Duration>,
    ) -> Result<DapEvent, DebugRuntimeError> {
        self.client.wait_for_event(events, timeout)?.ok_or_else(|| {
            DapError::Timeout {
                command: "launch".to_owned(),
                budget_ms: timeout
                    .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
                    .unwrap_or(0),
            }
            .into()
        })
    }

    fn resume(
        &mut self,
        command: &str,
        arguments: Value,
        timeout: Option<Duration>,
    ) -> Result<DebugStop, DebugRuntimeError> {
        let budget = session::OperationBudget::from_remaining(timeout)?;
        let response = match self.client.request(command, arguments, budget.remaining()) {
            Err(DapError::Timeout { .. }) => {
                return Err(DebugRuntimeError::DebugTimeout {
                    message: "debug operation timed out".to_owned(),
                    detail: extension_protocol::TimeoutDetail {
                        operation: operation_label(command).to_owned(),
                        layer: "dap".to_owned(),
                        budget_ms: timeout
                            .map(|budget| u64::try_from(budget.as_millis()).unwrap_or(u64::MAX))
                            .unwrap_or(0),
                    },
                });
            }
            result => result?,
        };
        ensure_success(response)?;
        self.stopped_thread_id = None;
        self.wait_after_resume(command, timeout, &budget)
    }

    fn wait_after_resume(
        &mut self,
        command: &str,
        timeout: Option<Duration>,
        budget: &session::OperationBudget,
    ) -> Result<DebugStop, DebugRuntimeError> {
        match self
            .client
            .wait_for_event(&["stopped", "exited", "terminated"], budget.remaining())
        {
            Ok(Some(event)) => {
                let mut stop = self.decode_stop_event(event);
                if let Some(thread) = stop.thread_id {
                    stop.top_frame = self
                        .stack(thread, budget.remaining())
                        .ok()
                        .and_then(|frames| frames.into_iter().next());
                }
                Ok(stop)
            }
            Ok(None) | Err(DapError::Timeout { .. }) => {
                Ok(self.timeout_stop(operation_label(command), timeout))
            }
            Err(DapError::AdapterExited) => Ok(DebugStop {
                state: DebugSessionState::Terminated,
                reason: Some("adapter_exited".to_owned()),
                thread_id: None,
                top_frame: None,
                hit_breakpoint_ids: Vec::new(),
                timed_out: false,
                error: None,
                exit_code: None,
                output_since: self.drain_output_events(),
            }),
            Err(error) => Err(error.into()),
        }
    }

    fn decode_stop_event(&mut self, event: DapEvent) -> DebugStop {
        let output_since = self.drain_output_events();
        match event.event.as_str() {
            "stopped" => {
                let thread_id = event.body.get("threadId").and_then(Value::as_u64);
                self.stopped_thread_id = Some(thread_id.unwrap_or(1));
                let reason = event
                    .body
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                DebugStop {
                    state: DebugSessionState::Stopped,
                    reason,
                    thread_id,
                    top_frame: None,
                    hit_breakpoint_ids: event
                        .body
                        .get("hitBreakpointIds")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_u64)
                        .collect(),
                    timed_out: false,
                    error: None,
                    exit_code: None,
                    output_since,
                }
            }
            "exited" => DebugStop {
                state: DebugSessionState::Terminated,
                reason: Some("exited".to_owned()),
                thread_id: None,
                top_frame: None,
                hit_breakpoint_ids: Vec::new(),
                timed_out: false,
                error: None,
                exit_code: event.body.get("exitCode").and_then(Value::as_i64),
                output_since,
            },
            "terminated" => DebugStop {
                state: DebugSessionState::Terminated,
                reason: Some("terminated".to_owned()),
                thread_id: None,
                top_frame: None,
                hit_breakpoint_ids: Vec::new(),
                timed_out: false,
                error: None,
                exit_code: None,
                output_since,
            },
            _ => DebugStop {
                state: DebugSessionState::Running,
                reason: None,
                thread_id: None,
                top_frame: None,
                hit_breakpoint_ids: Vec::new(),
                timed_out: true,
                error: None,
                exit_code: None,
                output_since,
            },
        }
    }

    fn timeout_stop(&mut self, operation: &str, timeout: Option<Duration>) -> DebugStop {
        let budget_ms = timeout
            .map(|timeout| u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        DebugStop {
            state: DebugSessionState::Running,
            reason: Some("timeout".to_owned()),
            thread_id: None,
            top_frame: None,
            hit_breakpoint_ids: Vec::new(),
            timed_out: true,
            error: Some(RuntimeFailure {
                code: "debug-timeout".to_owned(),
                message: "debug operation timed out".to_owned(),
                data: Some(json!({
                    "operation": operation,
                    "layer": "dap",
                    "budget_ms": budget_ms,
                })),
            }),
            exit_code: None,
            output_since: self.drain_output_events(),
        }
    }

    fn drain_output_events(&mut self) -> Vec<types::DebugOutput> {
        self.client
            .drain_events()
            .into_iter()
            .filter(|event| event.event == "output")
            .filter_map(|event| {
                let text = event.body.get("output")?.as_str()?.to_owned();
                let output = types::DebugOutput {
                    sequence: self.next_output_sequence,
                    category: event
                        .body
                        .get("category")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    text,
                };
                self.next_output_sequence = self.next_output_sequence.saturating_add(1);
                Some(output)
            })
            .collect()
    }
}

fn operation_label(command: &str) -> &str {
    match command {
        "next" => "step",
        "reverseContinue" => "reverse_continue",
        "stepBack" => "step_back",
        "seekReplay" => "seek_replay",
        operation => operation,
    }
}

fn ensure_success(response: DapResponse) -> Result<(), DebugRuntimeError> {
    if response.success {
        return Ok(());
    }
    Err(DebugRuntimeError::LaunchFailed(
        response
            .message
            .unwrap_or_else(|| format!("debug adapter command {} failed", response.command)),
    ))
}

fn stack_frame_from_value(frame: &Value) -> Option<DebugStackFrame> {
    Some(DebugStackFrame {
        id: frame.get("id")?.as_u64()?,
        name: frame.get("name")?.as_str()?.to_owned(),
        path: frame
            .get("source")
            .and_then(|source| source.get("path"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        line: frame.get("line")?.as_u64()?,
        column: frame.get("column")?.as_u64()?,
    })
}

fn variable_from_value(variable: &Value) -> Option<DebugVariable> {
    Some(DebugVariable {
        name: variable.get("name")?.as_str()?.to_owned(),
        value: variable.get("value")?.as_str()?.to_owned(),
        r#type: variable
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_owned),
        variables_reference: variable
            .get("variablesReference")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    })
}

impl From<DapError> for DebugRuntimeError {
    fn from(error: DapError) -> Self {
        match error {
            DapError::InvalidTimeout => {
                DebugRuntimeError::InvalidParams("invalid debug operation timeout".to_owned())
            }
            DapError::Io(error) => DebugRuntimeError::LaunchFailed(error.to_string()),
            DapError::MalformedFrame(error) | DapError::MalformedMessage(error) => {
                DebugRuntimeError::LaunchFailed(error)
            }
            DapError::Timeout { command, budget_ms } => DebugRuntimeError::DebugTimeout {
                message: "debug operation timed out".to_owned(),
                detail: extension_protocol::TimeoutDetail {
                    operation: command,
                    layer: "dap".to_owned(),
                    budget_ms,
                },
            },
            DapError::AdapterExited => {
                DebugRuntimeError::AdapterExited("debug adapter exited".to_owned())
            }
        }
    }
}

#[cfg(unix)]
fn terminate_child(child: &mut Child) {
    let process_group_id = format!("-{}", child.id());
    let _ = Command::new("kill")
        .arg("-TERM")
        .arg("--")
        .arg(&process_group_id)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    std::thread::sleep(Duration::from_millis(50));
    if matches!(child.try_wait(), Ok(None)) {
        let _ = Command::new("kill")
            .arg("-KILL")
            .arg("--")
            .arg(&process_group_id)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    if matches!(child.try_wait(), Ok(None)) {
        let _ = child.kill();
    }
}

#[cfg(not(unix))]
fn terminate_child(child: &mut Child) {
    let _ = child.kill();
}

struct DebugProtocolIo<'a, R, W>
where
    R: Iterator<Item = Result<String, io::Error>>,
    W: Write,
{
    out: &'a Arc<Mutex<W>>,
    lines: &'a mut R,
    host_call_ids: &'a mut HostCallIdAllocator,
    queued: &'a mut VecDeque<QueuedFrame>,
}

fn debug_host_call<R>(
    out: &Arc<Mutex<impl Write>>,
    lines: &mut R,
    host_call_ids: &mut HostCallIdAllocator,
    method: &str,
    call: &HostCall,
    queued: &mut VecDeque<QueuedFrame>,
) -> Result<Value, HarnessError>
where
    R: Iterator<Item = Result<String, io::Error>>,
{
    host_call(out, lines, host_call_ids, method, call, queued)
}

#[cfg(test)]
#[test]
fn process_debug_adapter_session_maps_exited_event_with_exit_code() {
    struct ExactTestTransport {
        frames: VecDeque<Result<Option<Value>, DapError>>,
    }

    impl DapTransport for ExactTestTransport {
        fn send(&mut self, _message: &Value) -> Result<(), DapError> {
            Ok(())
        }

        fn recv(&mut self, _timeout: Option<Duration>) -> Result<Option<Value>, DapError> {
            self.frames.pop_front().unwrap_or(Ok(None))
        }
    }

    let transport = ExactTestTransport {
        frames: VecDeque::from([
            Ok(Some(json!({
                "seq": 10,
                "type": "response",
                "request_seq": 1,
                "command": "continue",
                "success": true,
                "body": {}
            }))),
            Ok(Some(json!({
                "seq": 11,
                "type": "event",
                "event": "exited",
                "body": { "exitCode": 0 }
            }))),
        ]),
    };
    let mut session = ProcessDebugAdapterSession {
        adapter_type: "fixture".to_owned(),
        launch_defaults: Map::new(),
        client: DapClient::new(Box::new(transport)),
        pending_gdb_launch: None,
        rr_gdb: false,
        stopped_thread_id: Some(1),
        next_output_sequence: 1,
    };

    let stop = session
        .continue_session(Some(Duration::from_millis(50)))
        .expect("exited event should produce a terminated stop");

    assert_eq!(stop.state, DebugSessionState::Terminated);
    assert_eq!(stop.reason.as_deref(), Some("exited"));
    assert_eq!(stop.exit_code, Some(0));
    assert!(!stop.timed_out);
}

#[cfg(test)]
#[test]
fn tower_debug_eval_at_maps_params_and_never_exposes_session_id() {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;

    use crate::protocol::{DebugAdapterConfig, DebugInitializeConfig};
    use crate::session::{DebugAdapterFactory, LaunchRequest, SessionManager};
    use crate::types::{DebugOutput, DebugScope, DebugThread, DebugVariable};

    #[derive(Default)]
    struct ExactEvalAtFactory;

    impl DebugAdapterFactory for ExactEvalAtFactory {
        fn start(
            &self,
            _request: &LaunchRequest,
        ) -> Result<Box<dyn DebugAdapterSession>, DebugRuntimeError> {
            Ok(Box::new(ExactEvalAtSession))
        }
    }

    struct ExactEvalAtSession;

    impl DebugAdapterSession for ExactEvalAtSession {
        fn initialize(&mut self, _timeout: Option<Duration>) -> Result<(), DebugRuntimeError> {
            Ok(())
        }

        fn launch(
            &mut self,
            _request: &LaunchRequest,
            _timeout: Option<Duration>,
        ) -> Result<(), DebugRuntimeError> {
            Ok(())
        }

        fn set_breakpoints(
            &mut self,
            breakpoints: &[DebugBreakpoint],
            _timeout: Option<Duration>,
        ) -> Result<Vec<DebugBreakpoint>, DebugRuntimeError> {
            Ok(breakpoints
                .iter()
                .enumerate()
                .map(|(index, breakpoint)| DebugBreakpoint {
                    verified: true,
                    verified_id: Some((index + 1) as u64),
                    ..breakpoint.clone()
                })
                .collect())
        }

        fn continue_session(
            &mut self,
            _timeout: Option<Duration>,
        ) -> Result<DebugStop, DebugRuntimeError> {
            Ok(DebugStop {
                state: DebugSessionState::Stopped,
                reason: Some("breakpoint".to_owned()),
                thread_id: Some(1),
                top_frame: Some(DebugStackFrame {
                    id: 10,
                    name: "main".to_owned(),
                    path: Some("src/main.rs".to_owned()),
                    line: 12,
                    column: 5,
                }),
                hit_breakpoint_ids: vec![1],
                timed_out: false,
                error: None,
                exit_code: None,
                output_since: vec![DebugOutput {
                    sequence: 1,
                    category: Some("stdout".to_owned()),
                    text: "building\n".to_owned(),
                }],
            })
        }

        fn step(
            &mut self,
            _thread_id: Option<u64>,
            _timeout: Option<Duration>,
        ) -> Result<DebugStop, DebugRuntimeError> {
            Err(DebugRuntimeError::LaunchFailed(
                "unexpected eval_at step call".to_owned(),
            ))
        }

        fn pause(
            &mut self,
            _thread_id: Option<u64>,
            _timeout: Option<Duration>,
        ) -> Result<DebugStop, DebugRuntimeError> {
            Err(DebugRuntimeError::LaunchFailed(
                "unexpected eval_at pause call".to_owned(),
            ))
        }

        fn threads(
            &mut self,
            _timeout: Option<Duration>,
        ) -> Result<Vec<DebugThread>, DebugRuntimeError> {
            Ok(vec![DebugThread {
                id: 1,
                name: "main".to_owned(),
            }])
        }

        fn stack(
            &mut self,
            _thread_id: u64,
            _timeout: Option<Duration>,
        ) -> Result<Vec<DebugStackFrame>, DebugRuntimeError> {
            Ok(vec![DebugStackFrame {
                id: 10,
                name: "main".to_owned(),
                path: Some("src/main.rs".to_owned()),
                line: 12,
                column: 5,
            }])
        }

        fn scopes(
            &mut self,
            _frame_id: u64,
            _timeout: Option<Duration>,
        ) -> Result<Vec<DebugScope>, DebugRuntimeError> {
            Ok(Vec::new())
        }

        fn variables(
            &mut self,
            _variables_reference: u64,
            _timeout: Option<Duration>,
        ) -> Result<Vec<DebugVariable>, DebugRuntimeError> {
            Ok(Vec::new())
        }

        fn evaluate(
            &mut self,
            _frame_id: u64,
            expression: &str,
            _timeout: Option<Duration>,
        ) -> Result<DebugVariable, DebugRuntimeError> {
            Ok(DebugVariable {
                name: expression.to_owned(),
                value: "42".to_owned(),
                r#type: Some("i32".to_owned()),
                variables_reference: 0,
            })
        }

        fn terminate(&mut self, _timeout: Duration) -> Result<(), DebugRuntimeError> {
            Ok(())
        }

        fn disconnect(&mut self, _timeout: Duration) -> Result<(), DebugRuntimeError> {
            Ok(())
        }
    }

    fn assert_object_has_no_key_recursively(value: &Value, forbidden: &str) {
        match value {
            Value::Object(map) => {
                assert!(
                    !map.contains_key(forbidden),
                    "debug eval-at response must not expose {forbidden}: {value}"
                );
                for child in map.values() {
                    assert_object_has_no_key_recursively(child, forbidden);
                }
            }
            Value::Array(items) => {
                for item in items {
                    assert_object_has_no_key_recursively(item, forbidden);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
    }

    let sessions = SessionManager::new(
        DebugInitializeConfig {
            languages: BTreeMap::from([(
                "rust".to_owned(),
                DebugAdapterConfig {
                    extensions: vec!["rs".to_owned()],
                    command: "fake-debug-adapter".to_owned(),
                    args: Vec::new(),
                    adapter_type: "fake".to_owned(),
                    launch: Map::new(),
                    default_timeout_secs: Some(1),
                    idle_ttl_secs: 60,
                },
            )]),
            record: None,
        },
        Arc::new(ExactEvalAtFactory),
    );

    let result = tools::tower_debug_eval_at(
        json!({
            "lang": "rust",
            "program": "target/debug/app",
            "breakpoint": {
                "path": "src/main.rs",
                "line": 12,
                "condition": "answer == 42"
            },
            "expressions": ["answer"],
            "timeout_ms": 1000
        }),
        &sessions,
    )
    .expect("eval_at should succeed");

    assert_eq!(result["hit"], true);
    assert_eq!(result["finished"], "stopped");
    assert_eq!(result["hits"][0]["evaluated"]["answer"]["value"], "42");
    assert_object_has_no_key_recursively(&result, "session_id");
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::{
        DapClient, DapError, DapTransport, DebugAdapterSession, DebugBreakpoint, DebugRuntimeError,
        DebugScope, DebugSessionState, DebugStackFrame, DebugStop, DebugThread, DebugVariable,
        ProcessDebugAdapterSession, dispatch_debug_tool, dispatch_rr_tool,
    };
    use crate::protocol::{DebugAdapterConfig, DebugInitializeConfig, DebugToolErrorCode};
    use crate::rr::{
        FakeRrPreflight, FakeRrRecorder, RR_UNSUPPORTED, RrPreflightStatus, RrRecordResult,
        RrRuntime, RrUnsupportedReason,
    };
    use crate::session::{DebugAdapterFactory, LaunchRequest, SessionManager};
    use crate::traces::{TracePolicy, TraceStore};

    #[test]
    fn main_dispatches_incoming_eval_at_requests_through_tower_debug_eval_at_and_preserves_spec_33_handlers()
     {
        struct DispatchOnlyFactory;

        impl DebugAdapterFactory for DispatchOnlyFactory {
            fn start(
                &self,
                _request: &LaunchRequest,
            ) -> Result<Box<dyn DebugAdapterSession>, DebugRuntimeError> {
                Err(DebugRuntimeError::LaunchFailed(
                    "adapter factory invoked for malformed params".to_owned(),
                ))
            }
        }

        let sessions = SessionManager::new(
            DebugInitializeConfig {
                languages: std::collections::BTreeMap::from([(
                    "rust".to_owned(),
                    DebugAdapterConfig {
                        extensions: vec!["rs".to_owned()],
                        command: "fake-debug-adapter".to_owned(),
                        args: Vec::new(),
                        adapter_type: "fake".to_owned(),
                        launch: serde_json::Map::new(),
                        default_timeout_secs: Some(1),
                        idle_ttl_secs: 60,
                    },
                )]),
                record: None,
            },
            Arc::new(DispatchOnlyFactory),
        );

        for tool_name in [
            "launch",
            "set_breakpoints",
            "continue",
            "step",
            "pause",
            "threads",
            "stack",
            "variables",
            "evaluate",
            "eval_at",
            "terminate",
            "disconnect",
            "sessions",
        ] {
            let params = if tool_name == "sessions" {
                json!({})
            } else {
                json!("malformed")
            };
            let result = dispatch_debug_tool(tool_name, params, &sessions);

            if tool_name == "sessions" {
                assert_eq!(
                    result.expect("sessions accepts empty object params"),
                    json!({ "sessions": [] })
                );
            } else {
                let error = result.expect_err("malformed params must be rejected");
                assert_eq!(
                    error.code,
                    DebugToolErrorCode::InvalidParams,
                    "{tool_name} must dispatch to its public facade and preserve invalid-param mapping"
                );
            }
        }
    }

    #[test]
    fn replay_specific_tool_dispatch_surfaces_reverse_unsupported_as_runtime_failure_for_live_sessions()
     {
        struct LiveAdapterFactory;
        struct LiveAdapter;

        impl DebugAdapterFactory for LiveAdapterFactory {
            fn start(
                &self,
                _request: &LaunchRequest,
            ) -> Result<Box<dyn DebugAdapterSession>, DebugRuntimeError> {
                Ok(Box::new(LiveAdapter))
            }
        }

        impl DebugAdapterSession for LiveAdapter {
            fn initialize(&mut self, _timeout: Option<Duration>) -> Result<(), DebugRuntimeError> {
                Ok(())
            }

            fn launch(
                &mut self,
                _request: &LaunchRequest,
                _timeout: Option<Duration>,
            ) -> Result<(), DebugRuntimeError> {
                Ok(())
            }

            fn set_breakpoints(
                &mut self,
                breakpoints: &[DebugBreakpoint],
                _timeout: Option<Duration>,
            ) -> Result<Vec<DebugBreakpoint>, DebugRuntimeError> {
                Ok(breakpoints.to_vec())
            }

            fn continue_session(
                &mut self,
                _timeout: Option<Duration>,
            ) -> Result<DebugStop, DebugRuntimeError> {
                Ok(stopped())
            }

            fn step(
                &mut self,
                _thread_id: Option<u64>,
                _timeout: Option<Duration>,
            ) -> Result<DebugStop, DebugRuntimeError> {
                Ok(stopped())
            }

            fn pause(
                &mut self,
                _thread_id: Option<u64>,
                _timeout: Option<Duration>,
            ) -> Result<DebugStop, DebugRuntimeError> {
                Ok(stopped())
            }

            fn threads(
                &mut self,
                _timeout: Option<Duration>,
            ) -> Result<Vec<DebugThread>, DebugRuntimeError> {
                Ok(Vec::new())
            }

            fn stack(
                &mut self,
                _thread_id: u64,
                _timeout: Option<Duration>,
            ) -> Result<Vec<DebugStackFrame>, DebugRuntimeError> {
                Ok(Vec::new())
            }

            fn scopes(
                &mut self,
                _frame_id: u64,
                _timeout: Option<Duration>,
            ) -> Result<Vec<DebugScope>, DebugRuntimeError> {
                Ok(Vec::new())
            }

            fn variables(
                &mut self,
                _variables_reference: u64,
                _timeout: Option<Duration>,
            ) -> Result<Vec<DebugVariable>, DebugRuntimeError> {
                Ok(Vec::new())
            }

            fn evaluate(
                &mut self,
                _frame_id: u64,
                expression: &str,
                _timeout: Option<Duration>,
            ) -> Result<DebugVariable, DebugRuntimeError> {
                Ok(DebugVariable {
                    name: expression.to_owned(),
                    value: "42".to_owned(),
                    r#type: None,
                    variables_reference: 0,
                })
            }

            fn terminate(&mut self, _timeout: Duration) -> Result<(), DebugRuntimeError> {
                Ok(())
            }

            fn disconnect(&mut self, _timeout: Duration) -> Result<(), DebugRuntimeError> {
                Ok(())
            }
        }

        fn stopped() -> DebugStop {
            DebugStop {
                state: DebugSessionState::Stopped,
                reason: Some("breakpoint".to_owned()),
                thread_id: Some(1),
                top_frame: None,
                hit_breakpoint_ids: Vec::new(),
                timed_out: false,
                error: None,
                exit_code: None,
                output_since: Vec::new(),
            }
        }

        let sessions = SessionManager::new(
            DebugInitializeConfig {
                languages: std::collections::BTreeMap::from([(
                    "rust".to_owned(),
                    DebugAdapterConfig {
                        extensions: vec!["rs".to_owned()],
                        command: "fake-debug-adapter".to_owned(),
                        args: Vec::new(),
                        adapter_type: "fake".to_owned(),
                        launch: serde_json::Map::new(),
                        default_timeout_secs: Some(1),
                        idle_ttl_secs: 60,
                    },
                )]),
                record: None,
            },
            Arc::new(LiveAdapterFactory),
        );
        let live = sessions
            .launch(LaunchRequest {
                language: "rust".to_owned(),
                program: "target/debug/app".to_owned(),
                cwd: None,
                args: Vec::new(),
                env: std::collections::BTreeMap::new(),
                launch_overrides: serde_json::Map::new(),
            })
            .expect("live session launch should establish a session for dispatch rejection");

        let result = dispatch_debug_tool(
            "reverse_continue",
            json!({ "session_id": live.session_id }),
            &sessions,
        )
        .expect("reverse_continue handler should return a structured tool payload");

        assert_eq!(result["ok"], false);
        assert_eq!(result["error"]["code"], "reverse_unsupported");
        assert_eq!(result["error"]["message"], "reverse_unsupported");
    }

    #[test]
    fn main_dispatches_record_requests_through_rr_runtime_and_returns_record_payload() {
        let mut rr_runtime = RrRuntime::with_parts(
            Box::new(FakeRrPreflight::new(RrPreflightStatus::Unsupported {
                reason: RrUnsupportedReason::UnsupportedCpu,
                message: "CPU lacks required rr support".to_owned(),
            })),
            Box::new(FakeRrRecorder::new(RrRecordResult {
                recordable: true,
                reason: None,
                trace_id: None,
                trace: None,
                exit_code: Some(0),
                output: Vec::new(),
                output_truncated: false,
                error: None,
            })),
            TraceStore::new(TracePolicy {
                trace_root: std::env::temp_dir().join("tower-record-dispatch-test"),
                ttl_secs: Some(60),
                max_traces: 20,
                record_timeout_secs: Some(60),
            }),
        );

        let result = dispatch_rr_tool(
            "record",
            json!({
                "language": "rust",
                "program": "target/debug/app",
                "args": ["--case", "smoke"],
                "cwd": null,
                "env": {},
                "timeout_ms": 250
            }),
            None,
            &mut rr_runtime,
        )
        .expect("record dispatch returns a structured result");

        assert_eq!(result["recordable"], false);
        assert_eq!(result["reason"], RR_UNSUPPORTED);
        assert_eq!(result["error"]["code"], RR_UNSUPPORTED);
        assert_eq!(
            result["error"]["data"],
            json!({ "unsupported_reason": "unsupported_cpu" })
        );

        let error = dispatch_rr_tool(
            "record",
            json!({
                "language": "rust",
                "program": "target/debug/app",
                "launch_overrides": {}
            }),
            None,
            &mut rr_runtime,
        )
        .expect_err("record dispatch must reject fields outside the public RecordParams contract");
        assert_eq!(error.code, DebugToolErrorCode::InvalidParams);
    }

    #[test]
    fn main_dispatches_rr_trace_and_origin_tools_through_public_handlers() {
        let mut rr_runtime = RrRuntime::with_parts(
            Box::new(FakeRrPreflight::new(RrPreflightStatus::Unsupported {
                reason: RrUnsupportedReason::UnsupportedCpu,
                message: "CPU lacks required rr support".to_owned(),
            })),
            Box::new(FakeRrRecorder::new(RrRecordResult {
                recordable: true,
                reason: None,
                trace_id: None,
                trace: None,
                exit_code: Some(0),
                output: Vec::new(),
                output_truncated: false,
                error: None,
            })),
            TraceStore::new(TracePolicy {
                trace_root: std::env::temp_dir().join("tower-rr-tool-dispatch-test"),
                ttl_secs: Some(60),
                max_traces: 20,
                record_timeout_secs: Some(60),
            }),
        );
        let sessions = SessionManager::new(
            DebugInitializeConfig {
                languages: std::collections::BTreeMap::new(),
                record: None,
            },
            Arc::new(DispatchNeverStartsFactory),
        );

        let traces = dispatch_rr_tool("traces", json!({}), Some(&sessions), &mut rr_runtime)
            .expect("traces dispatch must route to TraceStore-backed handler");
        let deleted = dispatch_rr_tool(
            "delete_trace",
            json!({ "trace_id": "missing-trace" }),
            Some(&sessions),
            &mut rr_runtime,
        )
        .expect("delete_trace dispatch must route to TraceStore-backed handler");
        let origin = dispatch_rr_tool(
            "find_origin",
            json!({
                "trace_id": "trace-origin",
                "language": "rust",
                "watch": "answer",
                "at": { "kind": "crash" }
            }),
            Some(&sessions),
            &mut rr_runtime,
        )
        .expect("find_origin dispatch must route to stable origin DTO handler");
        let record_and_origin = dispatch_rr_tool(
            "record_and_find_origin",
            json!({
                "record": {
                    "language": "rust",
                    "program": "target/debug/app",
                    "args": [],
                    "cwd": null,
                    "env": {},
                    "timeout_ms": 250
                },
                "origin": {
                    "language": "rust",
                    "watch": "answer",
                    "at": { "kind": "end" },
                    "timeout_secs": 1,
                    "max_depth": 2,
                    "max_children": 4
                }
            }),
            Some(&sessions),
            &mut rr_runtime,
        )
        .expect("record_and_find_origin dispatch must route to public combined handler");

        assert_eq!(traces, json!({ "traces": [] }));
        assert_eq!(deleted["deleted"], false);
        assert_eq!(deleted["error"]["code"], "trace_not_found");
        assert_eq!(origin["found"], false);
        assert_eq!(origin["reason"], "trace_not_found");
        assert_eq!(record_and_origin["record"]["recordable"], false);
        assert_eq!(record_and_origin["origin"], Value::Null);
    }

    struct DispatchNeverStartsFactory;

    impl DebugAdapterFactory for DispatchNeverStartsFactory {
        fn start(
            &self,
            _request: &LaunchRequest,
        ) -> Result<Box<dyn DebugAdapterSession>, DebugRuntimeError> {
            panic!("rr trace/origin dispatch tests must not start a debug adapter")
        }
    }

    struct ScriptedTransport {
        frames: VecDeque<Result<Option<Value>, DapError>>,
        sent: Arc<Mutex<Vec<Value>>>,
        receive_delay: Duration,
        received_timeouts: Arc<Mutex<Vec<Option<Duration>>>>,
    }

    impl ScriptedTransport {
        fn new(frames: Vec<Result<Option<Value>, DapError>>) -> Self {
            Self {
                frames: frames.into(),
                sent: Arc::new(Mutex::new(Vec::new())),
                receive_delay: Duration::ZERO,
                received_timeouts: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn sent_messages(&self) -> Arc<Mutex<Vec<Value>>> {
            Arc::clone(&self.sent)
        }
    }

    impl DapTransport for ScriptedTransport {
        fn send(&mut self, message: &Value) -> Result<(), DapError> {
            self.sent.lock().unwrap().push(message.clone());
            Ok(())
        }

        fn recv(&mut self, timeout: Option<Duration>) -> Result<Option<Value>, DapError> {
            self.received_timeouts.lock().unwrap().push(timeout);
            std::thread::sleep(self.receive_delay);
            self.frames.pop_front().unwrap_or(Ok(None))
        }
    }

    #[test]
    fn evaluate_maps_the_dap_result_to_the_requested_expression() {
        let transport = ScriptedTransport::new(vec![Ok(Some(json!({
            "type":"response","request_seq":1,"command":"evaluate","success":true,
            "body":{"result":"42","type":"u32","variablesReference":0}
        })))]);
        let value = process_session(transport)
            .evaluate(0, "value", None)
            .unwrap();
        assert_eq!(value.name, "value");
        assert_eq!(value.value, "42");
        assert_eq!(value.r#type.as_deref(), Some("u32"));
    }

    #[test]
    fn gdb_configures_before_launch_reply_and_waits_for_entry() {
        let response = |seq, command| {
            Ok(Some(json!({
                "type": "response", "request_seq": seq, "command": command, "success": true
            })))
        };
        let transport = ScriptedTransport::new(vec![
            Ok(Some(json!({"type":"event", "event":"initialized"}))),
            response(1, "launch"),
            response(2, "configurationDone"),
            Ok(Some(
                json!({"type":"event", "event":"stopped", "body":{"reason":"entry","threadId":7}}),
            )),
            response(3, "stackTrace"),
            response(4, "continue"),
            Err(DapError::Timeout {
                command: "recv".into(),
                budget_ms: 1000,
            }),
            Ok(Some(
                json!({"type":"event", "event":"exited", "body":{"exitCode":0}}),
            )),
        ]);
        let sent = transport.sent_messages();
        let mut session = process_session(transport);
        session.adapter_type = "gdb".to_owned();
        let timeout = Some(Duration::from_secs(1));
        let launch = serde_json::from_value(json!({"language":"rust","program":"app"})).unwrap();
        session.launch(&launch, timeout).unwrap();
        assert_eq!(sent.lock().unwrap()[0]["arguments"]["stopOnEntry"], true);
        session.set_breakpoints(&[], timeout).unwrap();
        let stop = session.initial_stop(timeout).unwrap().unwrap();
        assert_eq!(stop.reason.as_deref(), Some("entry"));
        assert_eq!(stop.thread_id, Some(7));
        assert!(stop.hit_breakpoint_ids.is_empty());
        assert_eq!(sent.lock().unwrap()[2]["arguments"]["threadId"], 7);
        assert!(session.continue_session(timeout).unwrap().timed_out);
        assert_eq!(
            session.continue_session(timeout).unwrap().exit_code,
            Some(0)
        );
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 4);
        assert_eq!(sent[3]["arguments"]["threadId"], 7);
    }

    #[test]
    fn gdb_running_launch_waits_for_the_next_event_without_sending_continue() {
        // configurationDone and launch responses can arrive in either order.
        let transport = ScriptedTransport::new(vec![
            Ok(Some(json!({"type":"event","event":"initialized"}))),
            Ok(Some(
                json!({"type":"response","request_seq":2,"command":"configurationDone","success":true}),
            )),
            Ok(Some(
                json!({"type":"response","request_seq":1,"command":"launch","success":true}),
            )),
            Ok(Some(
                json!({"type":"event","event":"stopped","body":{"reason":"breakpoint","threadId":9,"hitBreakpointIds":[31,47]}}),
            )),
            Ok(Some(
                json!({"type":"response","request_seq":3,"command":"stackTrace","success":true}),
            )),
        ]);
        let sent = transport.sent_messages();
        let mut session = process_session(transport);
        session.adapter_type = "gdb".to_owned();
        let launch = serde_json::from_value(json!({"language":"rust","program":"app",
            "launch_overrides":{"stopOnEntry":false}}))
        .unwrap();
        session.launch(&launch, None).unwrap();
        session.set_breakpoints(&[], None).unwrap();
        assert!(session.initial_stop(None).unwrap().is_none());
        let stop = session.continue_session(None).unwrap();
        assert_eq!(stop.thread_id, Some(9));
        assert_eq!(stop.hit_breakpoint_ids, vec![31, 47]);
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[2]["command"], "stackTrace");
    }

    #[test]
    fn breakpoint_sources_share_one_deadline_and_report_the_original_budget() {
        let mut transport = ScriptedTransport::new(vec![
            Ok(Some(
                json!({"seq":10,"type":"response","request_seq":1,"command":"setBreakpoints","success":true,"body":{"breakpoints":[]}}),
            )),
            Err(DapError::Timeout {
                command: "setBreakpoints".to_owned(),
                budget_ms: 1,
            }),
        ]);
        transport.receive_delay = Duration::from_millis(10);
        let received = Arc::clone(&transport.received_timeouts);
        let mut session = process_session(transport);
        let error = session
            .set_breakpoints(
                &[source_breakpoint("a.rs", 1), source_breakpoint("b.rs", 2)],
                Some(Duration::from_secs(1)),
            )
            .unwrap_err();
        assert!(
            matches!(error, DebugRuntimeError::DebugTimeout { detail, .. } if detail.budget_ms == 1000 && detail.operation == "setBreakpoints")
        );
        let received = received.lock().unwrap();
        assert_eq!(received.len(), 2);
        assert!(
            received[1].unwrap() < received[0].unwrap(),
            "second source must consume the first source's elapsed time"
        );
    }

    #[test]
    fn process_debug_adapter_sets_all_breakpoints_for_a_source_in_one_dap_request() {
        let transport = ScriptedTransport::new(vec![Ok(Some(json!({
            "seq": 10,
            "type": "response",
            "request_seq": 1,
            "command": "setBreakpoints",
            "success": true,
            "body": {
                "breakpoints": [
                    { "verified": true, "source": { "path": "/workspace/src/main.rs" }, "line": 13 },
                    { "verified": true, "id": 8 }
                ]
            }
        })))]);
        let sent = transport.sent_messages();
        let mut session = process_session(transport);

        let breakpoints = session
            .set_breakpoints(
                &[
                    source_breakpoint("src/main.rs", 12),
                    source_breakpoint("src/main.rs", 24),
                ],
                Some(Duration::from_millis(50)),
            )
            .expect("setBreakpoints should succeed");

        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["command"], "setBreakpoints");
        assert_eq!(sent[0]["arguments"]["source"]["path"], "src/main.rs");
        assert_eq!(
            sent[0]["arguments"]["breakpoints"],
            json!([
                { "line": 12, "condition": null, "hitCondition": null },
                { "line": 24, "condition": null, "hitCondition": null }
            ])
        );
        assert_eq!(
            breakpoints
                .iter()
                .map(|breakpoint| breakpoint.verified_id)
                .collect::<Vec<_>>(),
            vec![None, Some(8)]
        );
        assert_eq!(breakpoints[0].path, "/workspace/src/main.rs");
        assert_eq!(breakpoints[0].line, 13);
    }

    #[test]
    fn process_debug_adapter_maps_output_events_into_stop_output_since() {
        let transport = ScriptedTransport::new(vec![
            Ok(Some(json!({
                "seq": 10,
                "type": "response",
                "request_seq": 1,
                "command": "continue",
                "success": true,
                "body": {}
            }))),
            Ok(Some(json!({
                "seq": 11,
                "type": "event",
                "event": "output",
                "body": { "category": "stdout", "output": "ready\n" }
            }))),
            Ok(Some(json!({
                "seq": 12,
                "type": "event",
                "event": "stopped",
                "body": { "reason": "breakpoint", "threadId": 1 }
            }))),
            Ok(Some(json!({
                "seq": 13,
                "type": "response",
                "request_seq": 2,
                "command": "stackTrace",
                "success": true,
                "body": {
                    "stackFrames": [{
                        "id": 99,
                        "name": "main",
                        "source": { "path": "src/main.rs" },
                        "line": 12,
                        "column": 5
                    }]
                }
            }))),
        ]);
        let mut session = process_session(transport);

        let stop = session
            .continue_session(Some(Duration::from_millis(50)))
            .expect("continue should stop after output event");

        assert_eq!(stop.output_since.len(), 1);
        assert_eq!(stop.output_since[0].sequence, 1);
        assert_eq!(stop.output_since[0].category.as_deref(), Some("stdout"));
        assert_eq!(stop.output_since[0].text, "ready\n");
        assert_eq!(stop.top_frame.expect("top frame").id, 99);
    }

    #[test]
    fn process_debug_adapter_session_maps_exited_event_with_exit_code() {
        let transport = ScriptedTransport::new(vec![
            Ok(Some(json!({
                "seq": 10,
                "type": "response",
                "request_seq": 1,
                "command": "continue",
                "success": true,
                "body": {}
            }))),
            Ok(Some(json!({
                "seq": 11,
                "type": "event",
                "event": "exited",
                "body": { "exitCode": 0 }
            }))),
        ]);
        let mut session = process_session(transport);

        let stop = session
            .continue_session(Some(Duration::from_millis(50)))
            .expect("exited event should produce a terminated stop");

        assert_eq!(stop.state, DebugSessionState::Terminated);
        assert_eq!(stop.reason.as_deref(), Some("exited"));
        assert_eq!(stop.exit_code, Some(0));
        assert!(!stop.timed_out);
    }

    #[test]
    fn process_debug_adapter_session_resume_preserves_buffered_output_when_an_exited_event_is_observed()
     {
        let transport = ScriptedTransport::new(vec![
            Ok(Some(json!({
                "seq": 10,
                "type": "response",
                "request_seq": 1,
                "command": "continue",
                "success": true,
                "body": {}
            }))),
            Ok(Some(json!({
                "seq": 11,
                "type": "event",
                "event": "output",
                "body": { "category": "stdout", "output": "finished\n" }
            }))),
            Ok(Some(json!({
                "seq": 12,
                "type": "event",
                "event": "exited",
                "body": { "exitCode": 0 }
            }))),
        ]);
        let mut session = process_session(transport);

        let stop = session
            .continue_session(Some(Duration::from_millis(50)))
            .expect("exited event should preserve buffered output");

        assert_eq!(stop.output_since.len(), 1);
        assert_eq!(stop.output_since[0].category.as_deref(), Some("stdout"));
        assert_eq!(stop.output_since[0].text, "finished\n");
        assert_eq!(stop.exit_code, Some(0));
    }

    #[test]
    fn process_debug_adapter_session_resume_still_maps_timeout_to_timed_out_true_and_does_not_fabricate_exit_code()
     {
        let transport = ScriptedTransport::new(vec![
            Ok(Some(json!({
                "seq": 10,
                "type": "response",
                "request_seq": 1,
                "command": "continue",
                "success": true,
                "body": {}
            }))),
            Err(DapError::Timeout {
                command: "recv".to_owned(),
                budget_ms: 50,
            }),
        ]);
        let mut session = process_session(transport);

        let stop = session
            .continue_session(Some(Duration::from_millis(50)))
            .expect("timeout should be reported as a DebugStop");

        assert_eq!(stop.state, DebugSessionState::Running);
        assert!(stop.timed_out);
        assert_eq!(stop.exit_code, None);
    }

    #[test]
    fn process_debug_adapter_session_resume_preserves_buffered_output_when_adapter_exits_after_continue_response()
     {
        let transport = ScriptedTransport::new(vec![
            Ok(Some(json!({
                "seq": 9,
                "type": "event",
                "event": "output",
                "body": { "category": "stdout", "output": "cleanup\n" }
            }))),
            Ok(Some(json!({
                "seq": 10,
                "type": "response",
                "request_seq": 1,
                "command": "continue",
                "success": true,
                "body": {}
            }))),
            Err(DapError::AdapterExited),
        ]);
        let mut session = process_session(transport);

        let stop = session
            .continue_session(Some(Duration::from_millis(50)))
            .expect("adapter EOF after response is a terminated stop");

        assert_eq!(stop.state, DebugSessionState::Terminated);
        assert_eq!(stop.reason.as_deref(), Some("adapter_exited"));
        assert_eq!(stop.output_since.len(), 1);
        assert_eq!(stop.output_since[0].text, "cleanup\n");
    }

    fn process_session(transport: ScriptedTransport) -> ProcessDebugAdapterSession {
        ProcessDebugAdapterSession {
            adapter_type: "fixture".to_owned(),
            launch_defaults: serde_json::Map::new(),
            client: DapClient::new(Box::new(transport)),
            pending_gdb_launch: None,
            rr_gdb: false,
            stopped_thread_id: Some(1),
            next_output_sequence: 1,
        }
    }

    fn source_breakpoint(path: &str, line: u64) -> DebugBreakpoint {
        DebugBreakpoint {
            path: path.to_owned(),
            line,
            condition: None,
            hit_condition: None,
            verified: false,
            verified_id: None,
        }
    }
}
