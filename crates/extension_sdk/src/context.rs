use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex};

use extension_protocol::{HostCall, WorkspaceReadResult};
use extension_sidecar_harness::jsonrpc::HarnessError;
use extension_sidecar_harness::{HostCallIdAllocator, QueuedFrame, host_call};

use crate::{HostCallError, HostContext};

pub(crate) struct RuntimeContext<R, W> {
    lines: R,
    out: Arc<Mutex<W>>,
    ids: HostCallIdAllocator,
    queued: VecDeque<QueuedFrame>,
}

impl<R, W> RuntimeContext<R, W> {
    pub(crate) fn new(lines: R, out: Arc<Mutex<W>>, ids: HostCallIdAllocator) -> Self {
        Self {
            lines,
            out,
            ids,
            queued: VecDeque::new(),
        }
    }

    pub(crate) fn pop_queued(&mut self) -> Option<QueuedFrame> {
        self.queued.pop_front()
    }

    pub(crate) fn next_line(&mut self) -> Option<Result<String, std::io::Error>>
    where
        R: Iterator<Item = Result<String, std::io::Error>>,
    {
        self.lines.next()
    }
}

impl<R, W> HostContext for RuntimeContext<R, W>
where
    R: Iterator<Item = Result<String, std::io::Error>>,
    W: Write,
{
    fn read_file(&mut self, path: &str) -> Result<WorkspaceReadResult, HostCallError> {
        let result = host_call(
            &self.out,
            &mut self.lines,
            &mut self.ids,
            "workspace/readFile",
            &HostCall::ReadFile {
                path: path.to_owned(),
                strict: Some(true),
            },
            &mut self.queued,
        )
        .map_err(|error| match error {
            HarnessError::Io(_) => HostCallError::Transport,
            HarnessError::HostError(_) => HostCallError::Rejected,
            HarnessError::Parse(_) | HarnessError::MalformedResponse => {
                HostCallError::MalformedResponse
            }
        })?;

        serde_json::from_value(result).map_err(|_| HostCallError::InvalidResult)
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};
    use std::vec::IntoIter;

    use extension_protocol::WorkspaceReadResult;
    use extension_sidecar_harness::{HostCallIdAllocator, QueuedFrame};
    use serde_json::Value;

    use super::RuntimeContext;
    use crate::{HostCallError, HostContext};

    type TestLines = IntoIter<Result<String, io::Error>>;
    type TestRuntime = RuntimeContext<TestLines, Vec<u8>>;
    type SharedOutput = Arc<Mutex<Vec<u8>>>;

    fn runtime(
        start_id: u64,
        lines: Vec<Result<String, io::Error>>,
    ) -> (TestRuntime, SharedOutput) {
        let out = Arc::new(Mutex::new(Vec::new()));
        (
            RuntimeContext::new(
                lines.into_iter(),
                Arc::clone(&out),
                HostCallIdAllocator::new(start_id),
            ),
            out,
        )
    }

    fn written_envelope(out: &SharedOutput) -> Value {
        let bytes = out.lock().unwrap().clone();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn strict_workspace_read_uses_canonical_host_call() {
        let (mut context, out) = runtime(
            17,
            vec![Ok(
                r#"{"jsonrpc":"2.0","id":17,"result":{"status":"ok","content":"hello"}}"#
                    .to_owned(),
            )],
        );

        let result = context.read_file("src/lib.rs").unwrap();

        assert_eq!(
            result,
            WorkspaceReadResult::Ok {
                content: "hello".to_owned(),
            }
        );
        let expected: Value = serde_json::from_str(
            r#"{"jsonrpc":"2.0","id":17,"method":"workspace/readFile","params":{"type":"ReadFile","path":"src/lib.rs","strict":true}}"#,
        )
        .unwrap();
        assert_eq!(written_envelope(&out), expected);
    }

    #[test]
    fn host_call_context_matches_response_id_and_preserves_unrelated_frames() {
        let (mut context, out) = runtime(
            9,
            vec![
                Ok(r#"{"jsonrpc":"2.0","id":8,"result":{"status":"ok","content":"stale"}}"#.to_owned()),
                Ok(r#"{"jsonrpc":"2.0","id":"request-1","method":"invokeTool","params":{"name":"check"}}"#.to_owned()),
                Ok(r#"{"jsonrpc":"2.0","method":"deliverEvent","params":{"event":"changed"}}"#.to_owned()),
                Ok(r#"{"jsonrpc":"2.0","id":9,"result":{"status":"ok","content":"current"}}"#.to_owned()),
            ],
        );

        let result = context.read_file("src/current.rs").unwrap();

        assert_eq!(
            result,
            WorkspaceReadResult::Ok {
                content: "current".to_owned(),
            }
        );
        assert_eq!(
            context.pop_queued(),
            Some(QueuedFrame::Request {
                id: Some(Value::String("request-1".to_owned())),
                method: "invokeTool".to_owned(),
                params: serde_json::from_str(r#"{"name":"check"}"#).unwrap(),
            })
        );
        assert_eq!(
            context.pop_queued(),
            Some(QueuedFrame::Notification {
                method: "deliverEvent".to_owned(),
                params: serde_json::from_str(r#"{"event":"changed"}"#).unwrap(),
            })
        );
        assert_eq!(context.pop_queued(), None);

        let expected: Value = serde_json::from_str(
            r#"{"jsonrpc":"2.0","id":9,"method":"workspace/readFile","params":{"type":"ReadFile","path":"src/current.rs","strict":true}}"#,
        )
        .unwrap();
        assert_eq!(written_envelope(&out), expected);
    }

    #[test]
    fn host_call_io_failure_maps_to_transport() {
        let (mut context, out) = runtime(
            31,
            vec![Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "private transport detail",
            ))],
        );

        let error = context.read_file("src/lib.rs").unwrap_err();

        assert_eq!(error, HostCallError::Transport);
        assert_eq!(error.to_string(), "host call transport failed");
        assert!(!error.to_string().contains("private transport detail"));
        let expected: Value = serde_json::from_str(
            r#"{"jsonrpc":"2.0","id":31,"method":"workspace/readFile","params":{"type":"ReadFile","path":"src/lib.rs","strict":true}}"#,
        )
        .unwrap();
        assert_eq!(written_envelope(&out), expected);
    }

    #[test]
    fn host_call_parse_failure_maps_to_malformed_response() {
        let (mut context, _) = runtime(41, vec![Ok("{private parse detail".to_owned())]);

        let error = context.read_file("src/lib.rs").unwrap_err();

        assert_eq!(error, HostCallError::MalformedResponse);
        assert_eq!(error.to_string(), "malformed host response");
        assert!(!error.to_string().contains("private parse detail"));
    }

    #[test]
    fn host_call_malformed_envelope_maps_to_malformed_response() {
        let (mut context, _) = runtime(51, vec![Ok(r#"{"jsonrpc":"2.0","id":51}"#.to_owned())]);

        let error = context.read_file("src/lib.rs").unwrap_err();

        assert_eq!(error, HostCallError::MalformedResponse);
        assert_eq!(error.to_string(), "malformed host response");
    }

    #[test]
    fn host_call_error_payload_is_discarded_at_public_boundary() {
        let (mut context, _) = runtime(
            61,
            vec![Ok(
                r#"{"jsonrpc":"2.0","id":61,"error":{"code":-32000,"message":"private host payload","data":{"secret":"sentinel"}}}"#
                    .to_owned(),
            )],
        );

        let error = context.read_file("src/lib.rs").unwrap_err();

        assert_eq!(error, HostCallError::Rejected);
        assert_eq!(error.to_string(), "host call failed");
        assert!(!error.to_string().contains("private host payload"));
        assert!(!error.to_string().contains("sentinel"));
    }

    #[test]
    fn invalid_workspace_read_result_is_rejected() {
        let (mut context, _) = runtime(
            71,
            vec![Ok(
                r#"{"jsonrpc":"2.0","id":71,"result":{"status":"ok","content":17,"private":"sentinel"}}"#
                    .to_owned(),
            )],
        );

        let error = context.read_file("src/lib.rs").unwrap_err();

        assert_eq!(error, HostCallError::InvalidResult);
        assert_eq!(error.to_string(), "invalid host response");
        assert!(!error.to_string().contains("sentinel"));
    }
}
