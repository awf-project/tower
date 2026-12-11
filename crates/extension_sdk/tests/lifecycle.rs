mod support;

use serde_json::{Value, json};
use support::{
    FixtureProcess, POST_ERROR_WINDOW, assert_private_values_absent, expected_ack,
    expected_host_call, expected_observation, file_changed, host_read_ok, initialize,
    invalid_params_error, observe, shutdown,
};

const FIXTURE_CONTENT: &str = "fixture-content";

#[test]
fn lifecycle_dispatches_host_authored_event_before_clean_shutdown() {
    let mut process = FixtureProcess::spawn();
    let initialize_request = initialize(1);
    process.send(&initialize_request);
    assert_eq!(process.recv(), expected_host_call());
    process.send(&host_read_ok(FIXTURE_CONTENT));
    assert_eq!(
        process.recv().pointer("/result/type"),
        Some(&json!("Initialized"))
    );

    let first_observe = observe(2, json!({}));
    process.send(&first_observe);
    assert_eq!(process.recv(), expected_observation(2, false));

    let event = file_changed(3);
    process.send(&event);
    assert_eq!(process.recv(), expected_ack(3));

    process.send(&observe(4, json!({})));
    assert_eq!(process.recv(), expected_observation(4, true));

    process.send(&shutdown(5));
    assert_eq!(process.recv(), expected_ack(5));
    let output = process.finish();

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_private_values_absent(
        &output,
        &[
            json!(FIXTURE_CONTENT),
            initialize_request["params"].clone(),
            first_observe["params"].clone(),
            event["params"].clone(),
        ],
    );
}

#[test]
fn malformed_tool_params_return_invalid_params() {
    let invalid_params = [
        json!({"private-param": "object-value"}),
        json!(["array-value"]),
        json!("string-value"),
        json!(987_654_321),
        json!(true),
        Value::Null,
    ];

    for params in invalid_params {
        let mut process = FixtureProcess::spawn();
        let initialize_request = initialize(1);
        process.send(&initialize_request);
        assert_eq!(process.recv(), expected_host_call());
        process.send(&host_read_ok(FIXTURE_CONTENT));
        assert_eq!(
            process.recv().pointer("/result/type"),
            Some(&json!("Initialized"))
        );

        let invalid_request = observe(3, params.clone());
        process.send(&invalid_request);
        assert_eq!(process.recv(), invalid_params_error());
        process.assert_no_frame(POST_ERROR_WINDOW);

        process.send(&observe(4, json!({})));
        assert_eq!(process.recv(), expected_observation(4, false));
        process.send(&shutdown(5));
        assert_eq!(process.recv(), expected_ack(5));
        let output = process.finish();

        assert!(output.status.success());
        assert_private_values_absent(
            &output,
            &[
                json!(FIXTURE_CONTENT),
                initialize_request["params"].clone(),
                invalid_request["params"].clone(),
                params,
            ],
        );
        assert!(output.stderr.is_empty());
    }
}
