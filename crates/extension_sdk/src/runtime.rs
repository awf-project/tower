use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex};

use extension_protocol::{InitParams, PROTOCOL_VERSION, ProtocolError, Request, Response};
use extension_sidecar_harness::jsonrpc::HarnessError;
use extension_sidecar_harness::{
    HostCallIdAllocator, QueuedFrame, send_error, send_response, write_envelope,
};
use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;

use crate::{Plugin, PluginDescriptor, PluginError};

const HOST_CALL_ID_START: u64 = 10_000;
const METHOD_NOT_FOUND: i32 = -32_601;
const INVALID_REQUEST: i32 = -32_600;
const INVALID_PARAMS: i32 = -32_602;
const PARSE_ERROR: i32 = -32_700;
const HOST_CALL_FAILED: i32 = -32_000;

#[derive(Debug, Error)]
pub enum RunError {
    #[error("plugin descriptor rejected")]
    Descriptor { source: crate::DescriptorError },
    #[error("extension input failed")]
    Input { source: io::Error },
    #[error("extension output failed")]
    Output { source: io::Error },
    #[error("extension serialization failed")]
    Serialization { source: serde_json::Error },
}

/// Runs a plugin over the extension JSON-RPC stdio protocol.
///
/// ```no_run
/// use extension_sdk::{HostContext, Plugin, PluginError, Value};
///
/// struct Echo;
///
/// impl Plugin for Echo {
///     fn manifest_toml(&self) -> &'static str {
///         r#"
/// name = "echo"
/// version = "0.1.0"
/// command = ["echo_extension"]
///
/// [[tools]]
/// name = "echo"
/// description = "Echo input"
/// schema_json = '{"type":"object","properties":{}}'
/// "#
///     }
///
///     fn tool_bindings(&self) -> &'static [&'static str] {
///         &["echo"]
///     }
///
///     fn invoke_tool(
///         &mut self,
///         _name: &str,
///         params: Value,
///         _host: &mut dyn HostContext,
///     ) -> Result<Value, PluginError> {
///         Ok(params)
///     }
/// }
///
/// fn main() -> Result<(), extension_sdk::RunError> {
///     extension_sdk::run(Echo)
/// }
/// ```
pub fn run<P: Plugin>(plugin: P) -> Result<(), RunError> {
    let stdin = io::stdin();
    let stdout = io::stdout();

    run_with_io(plugin, stdin.lock().lines(), stdout.lock())
}

pub(crate) fn run_with_io<P, R, W>(mut plugin: P, reader: R, writer: W) -> Result<(), RunError>
where
    P: Plugin,
    R: Iterator<Item = Result<String, io::Error>>,
    W: Write,
{
    run_with_io_and_response_sender(&mut plugin, reader, writer, send_response)
}

fn run_with_io_and_response_sender<P, R, W, S>(
    plugin: &mut P,
    reader: R,
    writer: W,
    mut send_response: S,
) -> Result<(), RunError>
where
    P: Plugin,
    R: Iterator<Item = Result<String, io::Error>>,
    W: Write,
    S: FnMut(&Arc<Mutex<W>>, &Option<Value>, &Response) -> Result<(), HarnessError>,
{
    let descriptor =
        PluginDescriptor::from_plugin(plugin).map_err(|source| RunError::Descriptor { source })?;
    let out = Arc::new(Mutex::new(writer));
    let mut context = crate::context::RuntimeContext::new(
        reader,
        Arc::clone(&out),
        HostCallIdAllocator::new(HOST_CALL_ID_START),
    );

    loop {
        let frame = if let Some(frame) = context.pop_queued() {
            frame
        } else {
            let Some(line) = context.next_line() else {
                return Ok(());
            };
            let line = line.map_err(|source| RunError::Input { source })?;
            let envelope = match serde_json::from_str::<Value>(&line) {
                Ok(envelope) => envelope,
                Err(_) => {
                    send_fixed_error(&out, Value::Null, PARSE_ERROR, "Parse error")?;
                    continue;
                }
            };
            match validate_envelope(envelope) {
                Ok(frame) => frame,
                Err(id) => {
                    send_fixed_error(&out, id, INVALID_REQUEST, "Invalid Request")?;
                    continue;
                }
            }
        };

        if dispatch_frame(
            plugin,
            &descriptor,
            &mut context,
            &out,
            frame,
            &mut send_response,
        )? == LoopControl::Stop
        {
            flush_output(&out)?;
            return Ok(());
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InvokeToolParams {
    name: String,
    params: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoopControl {
    Continue,
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestError {
    MethodNotFound,
    InvalidParams,
}

fn validate_envelope(envelope: Value) -> Result<QueuedFrame, Value> {
    let Value::Object(object) = envelope else {
        return Err(Value::Null);
    };
    let response_id = request_id_from_object(&object);

    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(response_id);
    }
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return Err(response_id);
    };
    if object.contains_key("result") || object.contains_key("error") {
        return Err(response_id);
    }
    if object.get("id").is_some_and(|id| !valid_request_id(id)) {
        return Err(Value::Null);
    }

    let params = object.get("params").cloned().unwrap_or(Value::Null);
    match object.get("id").cloned() {
        Some(id) => Ok(QueuedFrame::Request {
            id: Some(id),
            method: method.to_owned(),
            params,
        }),
        None => Ok(QueuedFrame::Notification {
            method: method.to_owned(),
            params,
        }),
    }
}

fn request_id_from_object(object: &serde_json::Map<String, Value>) -> Value {
    object
        .get("id")
        .filter(|id| valid_request_id(id))
        .cloned()
        .unwrap_or(Value::Null)
}

fn valid_request_id(id: &Value) -> bool {
    matches!(id, Value::Null | Value::String(_) | Value::Number(_))
}

fn dispatch_frame<P, R, W, S>(
    plugin: &mut P,
    descriptor: &PluginDescriptor,
    context: &mut crate::context::RuntimeContext<R, W>,
    out: &Arc<Mutex<W>>,
    frame: QueuedFrame,
    send_response: &mut S,
) -> Result<LoopControl, RunError>
where
    P: Plugin,
    R: Iterator<Item = Result<String, io::Error>>,
    W: Write,
    S: FnMut(&Arc<Mutex<W>>, &Option<Value>, &Response) -> Result<(), HarnessError>,
{
    let (id, method, params) = match frame {
        QueuedFrame::Request { id, method, params } => (id, method, params),
        QueuedFrame::Notification { method, params } => (None, method, params),
        QueuedFrame::InvalidRequest { envelope } => {
            let id = match envelope {
                Value::Object(object) => request_id_from_object(&object),
                _ => Value::Null,
            };
            send_fixed_error(out, id, INVALID_REQUEST, "Invalid Request")?;
            return Ok(LoopControl::Continue);
        }
    };

    let request = match parse_request(&method, params) {
        Ok(request) => request,
        Err(RequestError::MethodNotFound) => {
            send_request_error(out, &id, METHOD_NOT_FOUND, "Method not found")?;
            return Ok(LoopControl::Continue);
        }
        Err(RequestError::InvalidParams) => {
            send_request_error(out, &id, INVALID_PARAMS, "Invalid params")?;
            return Ok(LoopControl::Continue);
        }
    };

    match request {
        Request::Initialize(params) => {
            if params.protocol_version != PROTOCOL_VERSION {
                send_request_error(out, &id, INVALID_REQUEST, "Invalid Request")?;
                return Ok(LoopControl::Continue);
            }
            let result = plugin
                .initialize(&params, context)
                .map(|()| Response::Initialized(descriptor.init_result()));
            send_hook_result(out, &id, result, send_response)?;
            Ok(LoopControl::Continue)
        }
        Request::InvokeTool { name, params } => {
            if !descriptor
                .manifest()
                .tools
                .iter()
                .any(|tool| tool.name == name)
            {
                send_request_error(out, &id, METHOD_NOT_FOUND, "Method not found")?;
                return Ok(LoopControl::Continue);
            }
            let result = plugin
                .invoke_tool(&name, params, context)
                .map(Response::ToolResult);
            send_hook_result(out, &id, result, send_response)?;
            Ok(LoopControl::Continue)
        }
        Request::DeliverEvent(event) => {
            let result = plugin.deliver_event(event, context).map(|()| Response::Ack);
            send_hook_result(out, &id, result, send_response)?;
            Ok(LoopControl::Continue)
        }
        Request::Shutdown => {
            let result = plugin.shutdown(context).map(|()| Response::Ack);
            let succeeded = result.is_ok();
            send_hook_result(out, &id, result, send_response)?;
            Ok(if succeeded {
                LoopControl::Stop
            } else {
                LoopControl::Continue
            })
        }
    }
}

fn parse_request(method: &str, params: Value) -> Result<Request, RequestError> {
    match method {
        "initialize" => serde_json::from_value::<InitParams>(params)
            .map(Request::Initialize)
            .map_err(|_| RequestError::InvalidParams),
        "invokeTool" => serde_json::from_value::<InvokeToolParams>(params)
            .map(|params| Request::InvokeTool {
                name: params.name,
                params: params.params,
            })
            .map_err(|_| RequestError::InvalidParams),
        "deliverEvent" => serde_json::from_value(params)
            .map(Request::DeliverEvent)
            .map_err(|_| RequestError::InvalidParams),
        "shutdown" if params.is_null() => Ok(Request::Shutdown),
        "shutdown" => Err(RequestError::InvalidParams),
        _ => Err(RequestError::MethodNotFound),
    }
}

fn send_hook_result<W, S>(
    out: &Arc<Mutex<W>>,
    id: &Option<Value>,
    result: Result<Response, PluginError>,
    send_response: &mut S,
) -> Result<(), RunError>
where
    W: Write,
    S: FnMut(&Arc<Mutex<W>>, &Option<Value>, &Response) -> Result<(), HarnessError>,
{
    let Some(response_id) = id else {
        return Ok(());
    };

    match result {
        Ok(response) => send_response(out, id, &response).map_err(map_harness_write_error),
        Err(PluginError::HostCall { .. }) => send_fixed_error(
            out,
            response_id.clone(),
            HOST_CALL_FAILED,
            "Host call failed",
        ),
        Err(PluginError::Protocol { error }) => send_protocol_error(out, response_id, error),
    }
}

fn send_request_error<W: Write>(
    out: &Arc<Mutex<W>>,
    id: &Option<Value>,
    code: i32,
    message: &str,
) -> Result<(), RunError> {
    if let Some(id) = id {
        send_fixed_error(out, id.clone(), code, message)?;
    }
    Ok(())
}

fn send_fixed_error<W: Write>(
    out: &Arc<Mutex<W>>,
    id: Value,
    code: i32,
    message: &str,
) -> Result<(), RunError> {
    send_error(out, &Some(id), code, message).map_err(map_harness_write_error)
}

fn send_protocol_error<W: Write>(
    out: &Arc<Mutex<W>>,
    id: &Value,
    error: ProtocolError,
) -> Result<(), RunError> {
    let error = match error.data {
        Some(data) => json!({
            "code": error.code,
            "message": error.message,
            "data": data,
        }),
        None => json!({
            "code": error.code,
            "message": error.message,
        }),
    };
    write_envelope(
        out,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": error,
        }),
    )
    .map_err(map_harness_write_error)
}

fn flush_output<W: Write>(out: &Arc<Mutex<W>>) -> Result<(), RunError> {
    let mut out = out.lock().map_err(|_| RunError::Output {
        source: io::Error::other("output lock poisoned"),
    })?;
    out.flush().map_err(|source| RunError::Output { source })
}

fn map_harness_write_error(error: HarnessError) -> RunError {
    match error {
        HarnessError::Io(source) => RunError::Output { source },
        HarnessError::Parse(source) => RunError::Serialization { source },
        HarnessError::HostError(_) | HarnessError::MalformedResponse => RunError::Output {
            source: io::Error::other("extension output protocol failure"),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::io;
    use std::sync::{Arc, Mutex};

    use extension_protocol::{Event, PROTOCOL_VERSION, ProtocolError};
    use serde_json::{Value, json};

    use super::*;
    use crate::{HostContext, PluginError};

    const MANIFEST: &str = r#"
name = "runtime_test"
version = "0.1.0"
command = ["runtime_test_extension"]

[[tools]]
name = "echo"
description = "Echo input"
schema_json = '{"type":"object","properties":{}}'

[events]
subscribe = ["event/fileIndexed"]

[capabilities]
required = ["read_file"]
"#;

    const INVALID_MANIFEST: &str = "name = [\"private descriptor marker\"";

    #[derive(Clone, Copy)]
    enum Behavior {
        Echo,
        InitializeHostRead,
        InvokeHostRead,
        ProtocolError,
    }

    #[derive(Default)]
    struct HookState {
        initialized: usize,
        invoked: Vec<String>,
        events: Vec<Event>,
        shutdowns: usize,
    }

    struct TestPlugin {
        manifest: &'static str,
        bindings: &'static [&'static str],
        behavior: Behavior,
        state: Arc<Mutex<HookState>>,
        timeline: Option<Arc<Mutex<Vec<&'static str>>>>,
    }

    impl TestPlugin {
        fn new(behavior: Behavior) -> (Self, Arc<Mutex<HookState>>) {
            let state = Arc::new(Mutex::new(HookState::default()));
            (
                Self {
                    manifest: MANIFEST,
                    bindings: &["echo"],
                    behavior,
                    state: Arc::clone(&state),
                    timeline: None,
                },
                state,
            )
        }

        fn invalid_descriptor() -> Self {
            Self {
                manifest: INVALID_MANIFEST,
                bindings: &[],
                behavior: Behavior::Echo,
                state: Arc::new(Mutex::new(HookState::default())),
                timeline: None,
            }
        }

        fn with_timeline(mut self, timeline: Arc<Mutex<Vec<&'static str>>>) -> Self {
            self.timeline = Some(timeline);
            self
        }

        fn record(&self, event: &'static str) {
            if let Some(timeline) = &self.timeline {
                timeline.lock().unwrap().push(event);
            }
        }
    }

    impl Plugin for TestPlugin {
        fn manifest_toml(&self) -> &'static str {
            self.manifest
        }

        fn tool_bindings(&self) -> &'static [&'static str] {
            self.bindings
        }

        fn initialize(
            &mut self,
            _params: &extension_protocol::InitParams,
            host: &mut dyn HostContext,
        ) -> Result<(), PluginError> {
            self.record("initialize:start");
            self.state.lock().unwrap().initialized += 1;
            if matches!(self.behavior, Behavior::InitializeHostRead) {
                host.read_file("src/init.rs")?;
            }
            self.record("initialize:done");
            Ok(())
        }

        fn invoke_tool(
            &mut self,
            name: &str,
            params: Value,
            host: &mut dyn HostContext,
        ) -> Result<Value, PluginError> {
            self.record("invoke");
            self.state.lock().unwrap().invoked.push(name.to_owned());
            match self.behavior {
                Behavior::InvokeHostRead => {
                    host.read_file("src/tool.rs")?;
                    Ok(params)
                }
                Behavior::ProtocolError => Err(PluginError::Protocol {
                    error: ProtocolError {
                        code: -32_042,
                        message: "Author supplied failure".to_owned(),
                        data: Some(json!({"retry": false})),
                    },
                }),
                Behavior::Echo | Behavior::InitializeHostRead => Ok(params),
            }
        }

        fn deliver_event(
            &mut self,
            event: Event,
            _host: &mut dyn HostContext,
        ) -> Result<(), PluginError> {
            self.record("event");
            self.state.lock().unwrap().events.push(event);
            Ok(())
        }

        fn shutdown(&mut self, _host: &mut dyn HostContext) -> Result<(), PluginError> {
            self.record("shutdown");
            self.state.lock().unwrap().shutdowns += 1;
            Ok(())
        }
    }

    #[derive(Clone, Default)]
    struct CapturingWriter {
        capture: Arc<Mutex<Capture>>,
        timeline: Option<Arc<Mutex<Vec<&'static str>>>>,
    }

    #[derive(Default)]
    struct Capture {
        bytes: Vec<u8>,
        flushes: usize,
    }

    impl CapturingWriter {
        fn with_timeline(timeline: Arc<Mutex<Vec<&'static str>>>) -> Self {
            Self {
                capture: Arc::new(Mutex::new(Capture::default())),
                timeline: Some(timeline),
            }
        }

        fn envelopes(&self) -> Vec<Value> {
            let bytes = self.capture.lock().unwrap().bytes.clone();
            String::from_utf8(bytes)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }

        fn text(&self) -> String {
            String::from_utf8(self.capture.lock().unwrap().bytes.clone()).unwrap()
        }

        fn flushes(&self) -> usize {
            self.capture.lock().unwrap().flushes
        }
    }

    impl Write for CapturingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.capture.lock().unwrap().bytes.extend_from_slice(buf);
            if buf.contains(&b'\n')
                && let Some(timeline) = &self.timeline
            {
                timeline.lock().unwrap().push("response");
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.capture.lock().unwrap().flushes += 1;
            Ok(())
        }
    }

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "private output marker",
            ))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct PollTrackingReader {
        polled: Arc<Mutex<bool>>,
    }

    impl Iterator for PollTrackingReader {
        type Item = Result<String, io::Error>;

        fn next(&mut self) -> Option<Self::Item> {
            *self.polled.lock().unwrap() = true;
            None
        }
    }

    fn line(value: Value) -> Result<String, io::Error> {
        Ok(value.to_string())
    }

    fn initialize(id: Value, protocol_version: u32) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "protocol_version": protocol_version,
                "client_info": "runtime-test"
            }
        })
    }

    fn invoke(id: Value, name: &str, params: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "invokeTool",
            "params": {"name": name, "params": params}
        })
    }

    fn event(id: Option<Value>, path: &str) -> Value {
        let mut envelope = json!({
            "jsonrpc": "2.0",
            "method": "deliverEvent",
            "params": {"type": "FileIndexed", "file_id": 7, "path": path}
        });
        if let Some(id) = id {
            envelope["id"] = id;
        }
        envelope
    }

    fn shutdown(id: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": "shutdown"})
    }

    fn initialized(id: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "type": "Initialized",
                "data": {
                    "tools": [{
                        "name": "echo",
                        "description": "Echo input",
                        "schema_json": "{\"type\":\"object\",\"properties\":{}}"
                    }],
                    "events": ["event/fileIndexed"],
                    "capabilities": ["read_file"]
                }
            }
        })
    }

    fn tool_result(id: Value, result: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"type": "ToolResult", "data": result}
        })
    }

    fn ack(id: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "result": {"type": "Ack"}})
    }

    fn protocol_error(id: Value, code: i32, message: &str) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message}
        })
    }

    fn run_captured(
        plugin: TestPlugin,
        input: Vec<Result<String, io::Error>>,
    ) -> (Result<(), RunError>, CapturingWriter) {
        let output = CapturingWriter::default();
        let result = run_with_io(plugin, input.into_iter(), output.clone());
        (result, output)
    }

    #[test]
    fn descriptor_failure_returns_descriptor_run_error() {
        let output = CapturingWriter::default();
        let polled = Arc::new(Mutex::new(false));

        let error = run_with_io(
            TestPlugin::invalid_descriptor(),
            PollTrackingReader {
                polled: Arc::clone(&polled),
            },
            output.clone(),
        )
        .unwrap_err();

        assert!(matches!(error, RunError::Descriptor { .. }));
        assert_eq!(error.to_string(), "plugin descriptor rejected");
        assert!(!error.to_string().contains("private descriptor marker"));
        assert!(
            error
                .source()
                .and_then(|source| source.downcast_ref::<crate::DescriptorError>())
                .is_some()
        );
        assert!(output.envelopes().is_empty());
        assert!(!*polled.lock().unwrap());
    }

    #[test]
    fn input_failure_returns_input_run_error() {
        let (plugin, _) = TestPlugin::new(Behavior::Echo);
        let output = CapturingWriter::default();
        let input = vec![Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "private input marker",
        ))];

        let error = run_with_io(plugin, input.into_iter(), output.clone()).unwrap_err();

        assert!(matches!(error, RunError::Input { .. }));
        assert_eq!(error.to_string(), "extension input failed");
        assert!(!error.to_string().contains("private input marker"));
        let source = error
            .source()
            .and_then(|source| source.downcast_ref::<io::Error>())
            .unwrap();
        assert_eq!(source.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(source.to_string(), "private input marker");
        assert!(output.envelopes().is_empty());
    }

    #[test]
    fn output_failure_returns_output_run_error() {
        let (plugin, _) = TestPlugin::new(Behavior::Echo);
        let input = vec![line(initialize(json!(1), PROTOCOL_VERSION))];

        let error = run_with_io(plugin, input.into_iter(), FailingWriter).unwrap_err();

        assert!(matches!(error, RunError::Output { .. }));
        assert_eq!(error.to_string(), "extension output failed");
        assert!(!error.to_string().contains("private output marker"));
        let source = error
            .source()
            .and_then(|source| source.downcast_ref::<io::Error>())
            .unwrap();
        assert_eq!(source.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(source.to_string(), "private output marker");
    }

    #[test]
    fn serialization_failure_returns_serialization_run_error() {
        struct FailingSerialize;

        impl serde::Serialize for FailingSerialize {
            fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                Err(serde::ser::Error::custom("private serialization marker"))
            }
        }

        let (mut plugin, state) = TestPlugin::new(Behavior::Echo);
        let output = CapturingWriter::default();
        let input = vec![line(initialize(json!(1), PROTOCOL_VERSION))];

        let error = run_with_io_and_response_sender(
            &mut plugin,
            input.into_iter(),
            output.clone(),
            |_out, _id, _response| {
                serde_json::to_value(FailingSerialize)
                    .map(|_| ())
                    .map_err(HarnessError::Parse)
            },
        )
        .unwrap_err();

        assert!(matches!(error, RunError::Serialization { .. }));
        assert_eq!(error.to_string(), "extension serialization failed");
        assert!(!error.to_string().contains("private serialization marker"));
        let source = error
            .source()
            .and_then(|source| source.downcast_ref::<serde_json::Error>())
            .unwrap();
        assert!(source.to_string().contains("private serialization marker"));
        assert_eq!(state.lock().unwrap().initialized, 1);
        assert!(output.envelopes().is_empty());
    }

    #[test]
    fn declared_tool_dispatches_successfully() {
        let (plugin, state) = TestPlugin::new(Behavior::Echo);
        let input = vec![
            line(initialize(json!(1), PROTOCOL_VERSION)),
            line(invoke(json!(2), "echo", json!({"text": "hello"}))),
            line(shutdown(json!(3))),
        ];

        let (result, output) = run_captured(plugin, input);

        assert!(result.is_ok());
        assert_eq!(
            output.envelopes(),
            vec![
                initialized(json!(1)),
                tool_result(json!(2), json!({"text": "hello"})),
                ack(json!(3))
            ]
        );
        assert_eq!(state.lock().unwrap().invoked, ["echo"]);
    }

    #[test]
    fn subscribed_event_dispatches_successfully() {
        let timeline = Arc::new(Mutex::new(Vec::new()));
        let (plugin, state) = TestPlugin::new(Behavior::Echo);
        let plugin = plugin.with_timeline(Arc::clone(&timeline));
        let output = CapturingWriter::with_timeline(Arc::clone(&timeline));
        let input = vec![
            line(initialize(json!(1), PROTOCOL_VERSION)),
            line(event(Some(json!(2)), "src/lib.rs")),
            line(shutdown(json!(3))),
        ];

        let result = run_with_io(plugin, input.into_iter(), output.clone());

        assert!(result.is_ok());
        assert_eq!(
            output.envelopes(),
            vec![initialized(json!(1)), ack(json!(2)), ack(json!(3))]
        );
        assert_eq!(
            state.lock().unwrap().events,
            [Event::FileIndexed {
                file_id: 7,
                path: "src/lib.rs".to_owned()
            }]
        );
        let timeline = timeline.lock().unwrap();
        let event_completed = timeline.iter().position(|entry| *entry == "event").unwrap();
        let event_acknowledgement = timeline
            .iter()
            .enumerate()
            .filter(|(_, entry)| **entry == "response")
            .nth(1)
            .map(|(index, _)| index)
            .unwrap();
        assert!(event_completed < event_acknowledgement);
    }

    #[test]
    fn event_notification_dispatches_without_response() {
        let (plugin, state) = TestPlugin::new(Behavior::Echo);
        let input = vec![
            line(initialize(json!(1), PROTOCOL_VERSION)),
            line(event(None, "src/lib.rs")),
            line(shutdown(json!(2))),
        ];

        let (result, output) = run_captured(plugin, input);

        assert!(result.is_ok());
        assert_eq!(
            output.envelopes(),
            vec![initialized(json!(1)), ack(json!(2))]
        );
        assert_eq!(state.lock().unwrap().events.len(), 1);
    }

    #[test]
    fn initialization_hook_completes_before_acknowledgement() {
        let timeline = Arc::new(Mutex::new(Vec::new()));
        let (plugin, state) = TestPlugin::new(Behavior::Echo);
        let plugin = plugin.with_timeline(Arc::clone(&timeline));
        let output = CapturingWriter::with_timeline(Arc::clone(&timeline));
        let input = vec![
            line(initialize(json!(1), PROTOCOL_VERSION)),
            line(shutdown(json!(2))),
        ];

        let result = run_with_io(plugin, input.into_iter(), output.clone());

        assert!(result.is_ok());
        assert_eq!(
            output.envelopes(),
            vec![initialized(json!(1)), ack(json!(2))]
        );
        assert_eq!(state.lock().unwrap().initialized, 1);
        let timeline = timeline.lock().unwrap();
        let completed = timeline
            .iter()
            .position(|event| *event == "initialize:done")
            .unwrap();
        let acknowledged = timeline
            .iter()
            .position(|event| *event == "response")
            .unwrap();
        assert!(completed < acknowledged);
    }

    #[test]
    fn shutdown_hook_completes_before_acknowledgement_and_stops_runtime() {
        let timeline = Arc::new(Mutex::new(Vec::new()));
        let (plugin, state) = TestPlugin::new(Behavior::Echo);
        let plugin = plugin.with_timeline(Arc::clone(&timeline));
        let output = CapturingWriter::with_timeline(Arc::clone(&timeline));
        let input = vec![
            line(initialize(json!(1), PROTOCOL_VERSION)),
            line(shutdown(json!(2))),
            line(invoke(json!(3), "echo", json!({"late": true}))),
        ];

        let result = run_with_io(plugin, input.into_iter(), output.clone());

        assert!(result.is_ok());
        assert_eq!(
            output.envelopes(),
            vec![initialized(json!(1)), ack(json!(2))]
        );
        assert!(output.flushes() >= 2);
        let state = state.lock().unwrap();
        assert_eq!(state.shutdowns, 1);
        assert!(state.invoked.is_empty());
        drop(state);
        let timeline = timeline.lock().unwrap();
        let shutdown = timeline
            .iter()
            .position(|event| *event == "shutdown")
            .unwrap();
        let acknowledgement = timeline
            .iter()
            .enumerate()
            .filter(|(_, event)| **event == "response")
            .nth(1)
            .map(|(index, _)| index)
            .unwrap();
        assert!(shutdown < acknowledgement);
    }

    #[test]
    fn unknown_method_returns_method_not_found() {
        let (plugin, state) = TestPlugin::new(Behavior::Echo);
        let input = vec![
            line(json!({
                "jsonrpc": "2.0",
                "id": "unknown-1",
                "method": "privateMethod",
                "params": {"secret": "marker"}
            })),
            line(shutdown(json!(2))),
        ];

        let (result, output) = run_captured(plugin, input);

        assert!(result.is_ok());
        assert_eq!(
            output.envelopes(),
            vec![
                protocol_error(json!("unknown-1"), -32_601, "Method not found"),
                ack(json!(2))
            ]
        );
        assert!(!output.text().contains("privateMethod"));
        assert!(!output.text().contains("marker"));
        assert_eq!(state.lock().unwrap().shutdowns, 1);
    }

    #[test]
    fn unknown_notification_emits_no_response() {
        let (plugin, state) = TestPlugin::new(Behavior::Echo);
        let input = vec![
            line(json!({
                "jsonrpc": "2.0",
                "method": "privateNotification",
                "params": {"secret": "marker"}
            })),
            line(shutdown(json!(2))),
        ];

        let (result, output) = run_captured(plugin, input);

        assert!(result.is_ok());
        assert_eq!(output.envelopes(), vec![ack(json!(2))]);
        assert!(!output.text().contains("privateNotification"));
        assert!(!output.text().contains("marker"));
        assert_eq!(state.lock().unwrap().shutdowns, 1);
    }

    #[test]
    fn unknown_tool_returns_method_not_found() {
        let (plugin, state) = TestPlugin::new(Behavior::Echo);
        let input = vec![
            line(initialize(json!(1), PROTOCOL_VERSION)),
            line(invoke(
                json!(2),
                "not_declared",
                json!({"secret": "marker"}),
            )),
            line(shutdown(json!(3))),
        ];

        let (result, output) = run_captured(plugin, input);

        assert!(result.is_ok());
        assert_eq!(
            output.envelopes(),
            vec![
                initialized(json!(1)),
                protocol_error(json!(2), -32_601, "Method not found"),
                ack(json!(3))
            ]
        );
        assert!(!output.text().contains("not_declared"));
        assert!(!output.text().contains("marker"));
        assert!(state.lock().unwrap().invoked.is_empty());
    }

    #[test]
    fn malformed_tool_params_return_invalid_params() {
        let (plugin, state) = TestPlugin::new(Behavior::Echo);
        let input = vec![
            line(initialize(json!(1), PROTOCOL_VERSION)),
            line(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "invokeTool",
                "params": {
                    "name": "echo",
                    "params": {"secret": "marker"},
                    "unexpected": true
                }
            })),
            line(shutdown(json!(3))),
        ];

        let (result, output) = run_captured(plugin, input);

        assert!(result.is_ok());
        assert_eq!(
            output.envelopes(),
            vec![
                initialized(json!(1)),
                protocol_error(json!(2), -32_602, "Invalid params"),
                ack(json!(3))
            ]
        );
        assert!(!output.text().contains("marker"));
        assert!(state.lock().unwrap().invoked.is_empty());
    }

    #[test]
    fn unsupported_protocol_version_returns_invalid_request_before_initialization() {
        let (plugin, state) = TestPlugin::new(Behavior::Echo);
        let input = vec![
            line(initialize(json!(1), PROTOCOL_VERSION + 1)),
            line(shutdown(json!(2))),
        ];

        let (result, output) = run_captured(plugin, input);

        assert!(result.is_ok());
        assert_eq!(
            output.envelopes(),
            vec![
                protocol_error(json!(1), -32_600, "Invalid Request"),
                ack(json!(2))
            ]
        );
        let state = state.lock().unwrap();
        assert_eq!(state.initialized, 0);
        assert_eq!(state.shutdowns, 1);
    }

    #[test]
    fn malformed_frame_returns_bounded_error_and_next_request_succeeds() {
        let (plugin, state) = TestPlugin::new(Behavior::Echo);
        let input = vec![
            Ok("{private malformed frame marker".to_owned()),
            line(shutdown(json!(2))),
        ];

        let (result, output) = run_captured(plugin, input);

        assert!(result.is_ok());
        assert_eq!(
            output.envelopes(),
            vec![
                protocol_error(Value::Null, -32_700, "Parse error"),
                ack(json!(2))
            ]
        );
        assert!(!output.text().contains("private malformed frame marker"));
        assert_eq!(state.lock().unwrap().shutdowns, 1);
    }

    #[test]
    fn invalid_request_returns_fixed_error() {
        let (plugin, state) = TestPlugin::new(Behavior::Echo);
        let input = vec![
            line(json!({"jsonrpc": "2.0", "id": "kept"})),
            line(json!({"jsonrpc": "2.0", "id": 42})),
            line(json!({"jsonrpc": "2.0", "id": null})),
            line(json!({"jsonrpc": "2.0"})),
            line(json!({
                "jsonrpc": "2.0",
                "id": true,
                "method": "initialize",
                "params": {"private": "marker"}
            })),
            line(json!({"jsonrpc": "2.0", "id": ["invalid"]})),
            line(json!({"jsonrpc": "2.0", "id": {"invalid": true}})),
            line(json!(["not", "an", "object"])),
            line(json!({
                "jsonrpc": "2.0",
                "id": "request-with-result",
                "method": "shutdown",
                "result": {"type": "Ack"}
            })),
            line(json!({
                "jsonrpc": "2.0",
                "id": "request-with-error",
                "method": "shutdown",
                "error": {"code": -32_000, "message": "private marker"}
            })),
            line(shutdown(json!(4))),
        ];

        let (result, output) = run_captured(plugin, input);

        assert!(result.is_ok());
        assert_eq!(
            output.envelopes(),
            vec![
                protocol_error(json!("kept"), -32_600, "Invalid Request"),
                protocol_error(json!(42), -32_600, "Invalid Request"),
                protocol_error(Value::Null, -32_600, "Invalid Request"),
                protocol_error(Value::Null, -32_600, "Invalid Request"),
                protocol_error(Value::Null, -32_600, "Invalid Request"),
                protocol_error(Value::Null, -32_600, "Invalid Request"),
                protocol_error(Value::Null, -32_600, "Invalid Request"),
                protocol_error(Value::Null, -32_600, "Invalid Request"),
                protocol_error(json!("request-with-result"), -32_600, "Invalid Request"),
                protocol_error(json!("request-with-error"), -32_600, "Invalid Request"),
                ack(json!(4))
            ]
        );
        assert!(!output.text().contains("marker"));
        assert_eq!(state.lock().unwrap().shutdowns, 1);
    }

    #[test]
    fn failed_host_call_returns_safe_protocol_error() {
        let (plugin, state) = TestPlugin::new(Behavior::InvokeHostRead);
        let input = vec![
            line(initialize(json!(1), PROTOCOL_VERSION)),
            line(invoke(json!(2), "echo", json!({"path": "src/tool.rs"}))),
            line(json!({
                "jsonrpc": "2.0",
                "id": 10_000,
                "error": {
                    "code": -32_000,
                    "message": "private host marker",
                    "data": {"secret": "host payload"}
                }
            })),
            line(shutdown(json!(3))),
        ];

        let (result, output) = run_captured(plugin, input);

        assert!(result.is_ok());
        assert_eq!(
            output.envelopes(),
            vec![
                initialized(json!(1)),
                json!({
                    "jsonrpc": "2.0",
                    "id": 10_000,
                    "method": "workspace/readFile",
                    "params": {
                        "type": "ReadFile",
                        "path": "src/tool.rs",
                        "strict": true
                    }
                }),
                protocol_error(json!(2), -32_000, "Host call failed"),
                ack(json!(3))
            ]
        );
        assert!(!output.text().contains("private host marker"));
        assert!(!output.text().contains("host payload"));
        let state = state.lock().unwrap();
        assert_eq!(state.invoked, ["echo"]);
        assert_eq!(state.shutdowns, 1);
    }

    #[test]
    fn plugin_protocol_error_maps_to_exact_error_envelope() {
        let (plugin, state) = TestPlugin::new(Behavior::ProtocolError);
        let input = vec![
            line(initialize(json!(1), PROTOCOL_VERSION)),
            line(invoke(json!(2), "echo", json!({"input": true}))),
            line(shutdown(json!(3))),
        ];

        let (result, output) = run_captured(plugin, input);

        assert!(result.is_ok());
        assert_eq!(
            output.envelopes(),
            vec![
                initialized(json!(1)),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "error": {
                        "code": -32_042,
                        "message": "Author supplied failure",
                        "data": {"retry": false}
                    }
                }),
                ack(json!(3))
            ]
        );
        assert!(output.envelopes()[1].get("result").is_none());
        assert_eq!(state.lock().unwrap().invoked, ["echo"]);
    }

    #[test]
    fn preserved_frames_replay_in_arrival_order_exactly_once() {
        let timeline = Arc::new(Mutex::new(Vec::new()));
        let (plugin, state) = TestPlugin::new(Behavior::InitializeHostRead);
        let plugin = plugin.with_timeline(Arc::clone(&timeline));
        let input = vec![
            line(initialize(json!(1), PROTOCOL_VERSION)),
            line(invoke(json!(2), "echo", json!({"queued": 1}))),
            line(event(None, "src/queued.rs")),
            line(json!({
                "jsonrpc": "2.0",
                "id": 10_000,
                "result": {"status": "ok", "content": "ready"}
            })),
            line(shutdown(json!(3))),
        ];

        let (result, output) = run_captured(plugin, input);

        assert!(result.is_ok());
        assert_eq!(
            output.envelopes(),
            vec![
                json!({
                    "jsonrpc": "2.0",
                    "id": 10_000,
                    "method": "workspace/readFile",
                    "params": {
                        "type": "ReadFile",
                        "path": "src/init.rs",
                        "strict": true
                    }
                }),
                initialized(json!(1)),
                tool_result(json!(2), json!({"queued": 1})),
                ack(json!(3))
            ]
        );
        let state = state.lock().unwrap();
        assert_eq!(state.initialized, 1);
        assert_eq!(state.invoked, ["echo"]);
        assert_eq!(
            state.events,
            [Event::FileIndexed {
                file_id: 7,
                path: "src/queued.rs".to_owned()
            }]
        );
        assert_eq!(state.shutdowns, 1);
        drop(state);
        assert_eq!(
            *timeline.lock().unwrap(),
            [
                "initialize:start",
                "initialize:done",
                "invoke",
                "event",
                "shutdown"
            ]
        );
    }

    #[test]
    fn deferred_invalid_request_returns_fixed_error_and_runtime_continues() {
        let timeline = Arc::new(Mutex::new(Vec::new()));
        let (plugin, state) = TestPlugin::new(Behavior::InitializeHostRead);
        let plugin = plugin.with_timeline(Arc::clone(&timeline));
        let input = vec![
            line(initialize(json!(1), PROTOCOL_VERSION)),
            line(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "shutdown",
                "result": {"type": "Ack"}
            })),
            line(json!({
                "jsonrpc": "2.0",
                "id": 10_000,
                "method": "shutdown",
                "error": {"code": -32_000, "message": "private marker"}
            })),
            line(json!({
                "jsonrpc": "2.0",
                "id": 10_000,
                "result": {"status": "ok", "content": "ready"}
            })),
            line(shutdown(json!(3))),
        ];

        let (result, output) = run_captured(plugin, input);

        assert!(result.is_ok());
        assert_eq!(
            output.envelopes(),
            vec![
                json!({
                    "jsonrpc": "2.0",
                    "id": 10_000,
                    "method": "workspace/readFile",
                    "params": {
                        "type": "ReadFile",
                        "path": "src/init.rs",
                        "strict": true
                    }
                }),
                initialized(json!(1)),
                protocol_error(json!(2), -32_600, "Invalid Request"),
                protocol_error(json!(10_000), -32_600, "Invalid Request"),
                ack(json!(3))
            ]
        );
        let state = state.lock().unwrap();
        assert_eq!(state.initialized, 1);
        assert_eq!(state.shutdowns, 1);
        drop(state);
        assert_eq!(
            *timeline.lock().unwrap(),
            ["initialize:start", "initialize:done", "shutdown"]
        );
    }
}
