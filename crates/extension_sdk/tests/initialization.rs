mod support;

use extension_protocol::envelope::JsonRpcResponse;
use extension_protocol::{Capability, ExtensionManifest, Response};
use serde_json::{Value, json};
use support::{
    FixtureProcess, assert_no_initialized_frame, assert_private_values_absent,
    assert_private_values_absent_from_all_frames, expected_ack, expected_host_call,
    host_call_failed_error, host_read_ok, initialize, shutdown,
};

const FIXTURE_CONTENT: &str = "fixture-content";
const SENSITIVE_HOST_PAYLOAD: &str = "sensitive-host-payload:/workspace/private.txt";
const FIXTURE_MANIFEST: &str = include_str!("../../../extensions/test_helper/sdk_extension.toml");

#[test]
fn fixture_input_failure_exits_with_fixed_stderr() {
    let mut process = FixtureProcess::spawn();
    process.send_raw(&[0xff, b'\n']);
    let output = process.finish();
    assert!(!output.status.success());
    assert!(output.frames.is_empty());
    assert_eq!(output.stderr, "sdk protocol fixture failed\n");
}

#[test]
fn initialization_host_calls_complete_before_acknowledgement() {
    let manifest: ExtensionManifest =
        toml::from_str(FIXTURE_MANIFEST).expect("parse sdk fixture manifest");
    let mut process = FixtureProcess::spawn();
    let initialize_request = initialize(1);

    process.send(&initialize_request);
    assert_eq!(process.recv(), expected_host_call());
    process.send(&host_read_ok(FIXTURE_CONTENT));

    let initialized_frame = process.recv();
    let envelope: JsonRpcResponse =
        serde_json::from_value(initialized_frame).expect("parse initialize response envelope");
    assert_eq!(envelope.jsonrpc, "2.0");
    assert_eq!(envelope.id, json!(1));
    assert!(envelope.error.is_none());
    let response: Response = serde_json::from_value(
        envelope
            .result
            .expect("initialize response must contain a result"),
    )
    .expect("parse typed initialize response");
    let Response::Initialized(metadata) = response else {
        panic!("initialize must return Response::Initialized");
    };
    let expected_capabilities: Vec<Capability> = manifest
        .capabilities
        .required
        .iter()
        .map(|name| {
            serde_json::from_value(Value::String(name.clone()))
                .expect("manifest capability must use its protocol wire name")
        })
        .collect();
    assert_eq!(metadata.tools, manifest.tools);
    assert_eq!(metadata.events, manifest.events.subscribe);
    assert_eq!(metadata.capabilities, expected_capabilities);

    process.send(&shutdown(2));
    assert_eq!(process.recv(), expected_ack(2));
    let output = process.finish();

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_private_values_absent(
        &output,
        &[
            json!(FIXTURE_CONTENT),
            host_read_ok(FIXTURE_CONTENT)["result"].clone(),
            initialize_request["params"].clone(),
        ],
    );
}

#[test]
fn initialization_host_call_failure_prevents_acknowledgement() {
    let host_error = json!({
        "jsonrpc": "2.0",
        "id": 10_000,
        "error": {
            "code": -32_001,
            "message": "workspace read rejected",
            "data": {"detail": SENSITIVE_HOST_PAYLOAD}
        }
    });
    let unexpected_result = host_read_ok("unexpected-fixture-value");

    for (reply, private_values) in [
        (
            host_error.clone(),
            vec![json!(SENSITIVE_HOST_PAYLOAD), host_error["error"].clone()],
        ),
        (
            unexpected_result.clone(),
            vec![
                json!("unexpected-fixture-value"),
                unexpected_result["result"].clone(),
            ],
        ),
    ] {
        let mut process = FixtureProcess::spawn();
        let initialize_request = initialize(1);
        process.send(&initialize_request);
        assert_eq!(process.recv(), expected_host_call());
        process.send(&reply);
        assert_eq!(process.recv(), host_call_failed_error());

        process.send(&shutdown(2));
        assert_eq!(process.recv(), expected_ack(2));
        let output = process.finish();

        assert!(output.status.success());
        assert_no_initialized_frame(&output);
        let mut forbidden = private_values;
        forbidden.push(json!(FIXTURE_CONTENT));
        forbidden.push(initialize_request["params"].clone());
        assert_private_values_absent_from_all_frames(&output, &forbidden);
        for line in output.stderr.lines() {
            assert!(!line.contains(SENSITIVE_HOST_PAYLOAD));
            assert!(!line.contains("unexpected-fixture-value"));
            assert!(!line.contains(FIXTURE_CONTENT));
        }
    }
}
