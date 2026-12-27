#![cfg(feature = "startup-test-hooks")]
#![allow(dead_code)]

#[path = "support/reload.rs"]
mod reload;

use std::{
    collections::{BTreeSet, HashSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use reload::{CandidateScenario, ReloadMilestone, ReloadProcessHarness};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest as _, Sha256};

const TRIAL_COUNT: usize = 100;
const WARMUP_COUNT: usize = 100;
const MEASURED_COUNT: usize = 1_000;
const PAYLOAD_WIDTH: usize = 64;
const RELOAD_P95_DEGRADATION_LIMIT: f64 = 0.10;
const PRIVACY_SENTINELS: [&str; 7] = [
    "benchmark-request-body-sentinel",
    "benchmark-workspace-path-sentinel",
    "benchmark-argv-sentinel",
    "benchmark-environment-sentinel",
    "benchmark-secret-sentinel",
    "benchmark-file-content-sentinel",
    "benchmark-hostname-sentinel",
];
const EXACTLY_ONCE_CONTROL_SEQUENCE: [&str; 7] = [
    "old invoke entered",
    "reload submitted",
    "pause observed",
    "queued call submitted",
    "old invoke released",
    "resume observed",
    "both completions checked",
];
const BASELINE_BLOCK_CONTROL_SEQUENCE: [&str; 2] =
    ["baseline block started", "baseline block completed"];
const RELOAD_BLOCK_CONTROL_SEQUENCE: [&str; 4] = [
    "reload submitted",
    "initialize entry observed",
    "initialization released on first call dispatch",
    "activation verified",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum BenchmarkScenario {
    ExactlyOnce,
    UnrelatedExtensionLatencyBaseline,
    UnrelatedExtensionLatencyReload,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct BenchmarkIdentity {
    workspace_id: String,
    seed: u64,
    control_sequence: Vec<String>,
    platform: String,
    cpu_count: usize,
    rustc_version: String,
    profile: String,
    executable_sha256: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct ReloadBuildIdentity {
    active_build: String,
    previous_build: String,
    active_generation: String,
    previous_generation: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct ReloadBenchmarkRecord {
    scenario: BenchmarkScenario,
    trial: usize,
    #[serde(flatten)]
    identity: BenchmarkIdentity,
    warmup_count: usize,
    measured_count: usize,
    #[serde(flatten)]
    build: ReloadBuildIdentity,
    admitted: bool,
    completions: usize,
    duplicate_completions: usize,
    orphaned_descendants: usize,
    latency_micros: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct LatencyDistribution {
    samples_micros: Vec<u64>,
    p95_micros: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct LatencyComparison {
    baseline: LatencyDistribution,
    reload: LatencyDistribution,
    records: Vec<ReloadBenchmarkRecord>,
    evidence_jsonl: String,
    // Payloads remain out of emitted evidence, but retaining their deterministic
    // derivation here proves both arms exercised the required same workload.
    baseline_payloads: Vec<String>,
    reload_payloads: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ExactlyOnceRun {
    records: Vec<ReloadBenchmarkRecord>,
    evidence_jsonl: String,
}

#[derive(Debug, Eq, PartialEq)]
enum LatencyAdmissionError {
    ExecutableDigestMismatch {
        baseline_digest: String,
        reload_digest: String,
    },
    ZeroBaselineP95 {
        evidence_jsonl: String,
    },
}

struct ReloadBenchmarkHarness {
    privacy_sentinels: [&'static str; PRIVACY_SENTINELS.len()],
}

impl ReloadBenchmarkHarness {
    fn new() -> Self {
        Self {
            privacy_sentinels: PRIVACY_SENTINELS,
        }
    }

    fn run_exactly_once_trials(&self) -> ExactlyOnceRun {
        let executable_sha256 = executable_sha256(Path::new(env!("CARGO_BIN_EXE_tower")));
        let mut records = Vec::with_capacity(TRIAL_COUNT);

        for trial in 0..TRIAL_COUNT {
            let started = Instant::now();
            let seed = 171_000 + trial as u64;
            let mut harness = ReloadProcessHarness::start_gated(1);

            let extension = harness.extension_name(0);
            let tool = harness.tool_name(0);
            let old_label = harness.active_label(0);
            let retired_owner = harness.owner_process_ids()[0];
            let retired_descendant = harness.active_descendant_process_id(&extension);
            let private_environment = private_environment(&self.privacy_sentinels);
            harness.gate_active_calls(&extension);
            harness.prepare_candidate_with_gate(
                &extension,
                CandidateScenario::Normal,
                "none",
                &[
                    self.privacy_sentinels[0],
                    self.privacy_sentinels[1],
                    &private_environment,
                    self.privacy_sentinels[2],
                ],
            );

            let first_client = harness.first_client();
            let second_client = harness.second_client();
            let old_call =
                first_client.call_async(&tool, private_request(0, &self.privacy_sentinels));
            harness.wait_for(ReloadMilestone::ActiveCallEntered);

            let reload_call =
                second_client.call_async("tower_extension_reload", json!({"extension": extension}));
            harness.wait_for(ReloadMilestone::AdmissionPaused);
            let candidate_owner = harness.candidate_process_id(0);
            let candidate_descendant = harness.candidate_descendant_process_id(0);
            let queued_call =
                first_client.call_async(&tool, private_request(1, &self.privacy_sentinels));

            harness.release(&extension, "invoke_tool_release");
            let old_completion = old_call.wait_retaining_completion();
            assert_eq!(old_completion.call.response["build_label"], old_label);
            assert_eq!(old_completion.call.response["completion_ordinal"], 1);

            harness.wait_for(ReloadMilestone::AdmissionResumed);
            let reload_completion = reload_call.wait_retaining_completion();
            let queued_completion = queued_call.wait_retaining_completion();
            let reload_response = &reload_completion.call.response;
            assert_activated_reload(reload_response, &extension);
            let build = reload_build_identity(reload_response);
            assert_ne!(queued_completion.call.response["build_label"], old_label);
            assert_eq!(queued_completion.call.response["completion_ordinal"], 1);
            old_completion.assert_no_additional_completion();
            queued_completion.assert_no_additional_completion();
            reload_completion.assert_no_additional_completion();

            let orphaned_descendants = inspect_handover_processes(
                retired_owner,
                retired_descendant,
                candidate_owner,
                candidate_descendant,
            );
            let record = ReloadBenchmarkRecord {
                scenario: BenchmarkScenario::ExactlyOnce,
                trial,
                identity: benchmark_identity(
                    seed,
                    &EXACTLY_ONCE_CONTROL_SEQUENCE,
                    &executable_sha256,
                ),
                warmup_count: 0,
                measured_count: 1,
                build,
                admitted: true,
                completions: 2,
                duplicate_completions: 0,
                orphaned_descendants,
                latency_micros: elapsed_micros(started),
            };
            emit_jsonl_evidence(
                io::stdout().lock(),
                &serialize_jsonl(std::slice::from_ref(&record)),
            );
            records.push(record);
            harness.shutdown_and_assert_all_owners_reaped();
        }

        ExactlyOnceRun {
            evidence_jsonl: serialize_jsonl(&records),
            records,
        }
    }

    fn run_latency_comparison(&self) -> LatencyComparison {
        let baseline_harness = ReloadProcessHarness::start_gated_sidecars_with_initialize_timeout(
            2,
            Duration::from_secs(10),
        );
        let reload_harness = ReloadProcessHarness::start_gated_sidecars_with_initialize_timeout(
            2,
            Duration::from_secs(10),
        );
        let baseline_digest = executable_sha256(&process_executable_path(
            baseline_harness.daemon_process_id(),
        ));
        let reload_digest =
            executable_sha256(&process_executable_path(reload_harness.daemon_process_id()));
        if let Err(error) =
            admit_after_matching_executable_digests(&baseline_digest, &reload_digest, || ())
        {
            baseline_harness.shutdown_and_assert_all_owners_reaped();
            reload_harness.shutdown_and_assert_all_owners_reaped();
            panic!("the same tested executable must be verified before measurement: {error:?}");
        }

        let baseline = self.measure_latency_arm(baseline_harness, false, &baseline_digest);
        let reload = self.measure_latency_arm(reload_harness, true, &reload_digest);
        let mut records = baseline.records;
        records.extend(reload.records);
        let evidence_jsonl = serialize_jsonl(&records);

        LatencyComparison {
            baseline: latency_distribution(baseline.samples_micros),
            reload: latency_distribution(reload.samples_micros),
            records,
            evidence_jsonl,
            baseline_payloads: baseline.payloads,
            reload_payloads: reload.payloads,
        }
    }

    fn time_unrelated_call(
        &self,
        harness: &ReloadProcessHarness,
        unrelated_client: &reload::ReloadMcpClient,
        unrelated_tool: &str,
        unrelated_label: &str,
        payload: &str,
        first_call: Option<bool>,
    ) -> u64 {
        if let Some(reload_enabled) = first_call {
            std::thread::scope(|scope| {
                let (dispatch, dispatched) = std::sync::mpsc::sync_channel(0);
                let harness_ref = harness;
                let release = scope.spawn(move || {
                    dispatched
                        .recv()
                        .expect("first-call dispatch signal must arrive");
                    if reload_enabled {
                        harness_ref.release_candidate("initialize_release");
                    }
                });
                let started = Instant::now();
                let pending = unrelated_client.call_async(
                    unrelated_tool,
                    json!({
                        "payload": payload,
                        "request_body": self.privacy_sentinels[0],
                    }),
                );
                dispatch
                    .send(())
                    .expect("release worker must observe first-call dispatch");
                let response = pending.wait().response;
                validate_unrelated_response(&response, unrelated_label);
                let latency_micros = elapsed_micros(started);
                release.join().expect("dispatch release worker joins");
                latency_micros
            })
        } else {
            let started = Instant::now();
            let response = unrelated_client
                .call_async(
                    unrelated_tool,
                    json!({
                        "payload": payload,
                        "request_body": self.privacy_sentinels[0],
                    }),
                )
                .wait()
                .response;
            validate_unrelated_response(&response, unrelated_label);
            elapsed_micros(started)
        }
    }

    fn measure_latency_arm(
        &self,
        mut harness: ReloadProcessHarness,
        reload_enabled: bool,
        executable_sha256: &str,
    ) -> LatencyArm {
        let target = harness.extension_name(0);
        let unrelated_tool = harness.tool_name(1);
        let unrelated_label = harness.active_label(1);
        let mut unrelated_client = harness.first_client();
        let reload_client = harness.second_client();
        let private_environment = private_environment(&self.privacy_sentinels);

        let mut active_owner = harness.owner_process_ids()[0];
        let mut active_descendant = harness.active_descendant_process_id(&target);
        let mut baseline_build = None;
        if !reload_enabled {
            harness.prepare_candidate_with_gate(
                &target,
                CandidateScenario::Normal,
                "none",
                &[
                    self.privacy_sentinels[0],
                    self.privacy_sentinels[1],
                    &private_environment,
                    self.privacy_sentinels[2],
                ],
            );
            let pending =
                reload_client.call_async("tower_extension_reload", json!({"extension": target}));
            let response = pending.wait().response;
            let candidate_owner = harness.candidate_process_id(0);
            let candidate_descendant = harness.candidate_descendant_process_id(0);
            assert_activated_reload(&response, &target);
            assert_eq!(
                inspect_handover_processes(
                    active_owner,
                    active_descendant,
                    candidate_owner,
                    candidate_descendant,
                ),
                0
            );
            active_owner = candidate_owner;
            active_descendant = candidate_descendant;
            baseline_build = Some(reload_build_identity(&response));
        }

        for request_index in 0..WARMUP_COUNT as u64 {
            let response = unrelated_client
                .call(
                    &unrelated_tool,
                    json!({"payload": benchmark_payload(request_index)}),
                )
                .response;
            validate_unrelated_response(&response, &unrelated_label);
        }

        let workspace_id = opaque_workspace_id(171_000, if reload_enabled { 1 } else { 0 });
        let scenario = if reload_enabled {
            BenchmarkScenario::UnrelatedExtensionLatencyReload
        } else {
            BenchmarkScenario::UnrelatedExtensionLatencyBaseline
        };
        let mut records = Vec::with_capacity(MEASURED_COUNT);
        let mut samples_micros = Vec::with_capacity(MEASURED_COUNT);
        let mut payloads = Vec::with_capacity(MEASURED_COUNT);

        for block in 0..(MEASURED_COUNT / 10) {
            let mut block_build = baseline_build.clone();
            let mut pending_reload = None;
            let mut candidate = None;
            if reload_enabled {
                harness.prepare_candidate_with_gate(
                    &target,
                    CandidateScenario::Normal,
                    "initialize",
                    &[
                        self.privacy_sentinels[0],
                        self.privacy_sentinels[1],
                        &private_environment,
                        self.privacy_sentinels[2],
                    ],
                );
                pending_reload = Some(
                    reload_client
                        .call_async("tower_extension_reload", json!({"extension": target})),
                );
                harness.wait_for(ReloadMilestone::CandidateInitializeEntered);
                candidate = Some((
                    harness.candidate_process_id(block),
                    harness.candidate_descendant_process_id(block),
                ));
            }

            let mut block_samples = Vec::with_capacity(10);
            for offset in 0..10 {
                let request_index = block * 10 + offset;
                let payload = benchmark_payload(request_index as u64);
                let latency_micros = self.time_unrelated_call(
                    &harness,
                    &unrelated_client,
                    &unrelated_tool,
                    &unrelated_label,
                    &payload,
                    (offset == 0).then_some(reload_enabled),
                );
                block_samples.push(latency_micros);
                payloads.push(payload);

                if reload_enabled && offset == 0 {
                    let response = pending_reload
                        .take()
                        .expect("reload block owns one pending reload")
                        .wait()
                        .response;
                    assert_activated_reload(&response, &target);
                    harness.wait_for(ReloadMilestone::AdmissionResumed);
                    block_build = Some(reload_build_identity(&response));
                }
            }

            let orphaned_descendants =
                if let Some((candidate_owner, candidate_descendant)) = candidate {
                    let count = inspect_handover_processes(
                        active_owner,
                        active_descendant,
                        candidate_owner,
                        candidate_descendant,
                    );
                    active_owner = candidate_owner;
                    active_descendant = candidate_descendant;
                    count
                } else {
                    inspect_active_processes(active_owner, active_descendant)
                };
            let build = block_build.expect("each latency arm has real build identity");
            let controls = latency_control_sequence(block, reload_enabled);
            for (offset, latency_micros) in block_samples.into_iter().enumerate() {
                let trial = block * 10 + offset;
                samples_micros.push(latency_micros);
                records.push(ReloadBenchmarkRecord {
                    scenario,
                    trial,
                    identity: BenchmarkIdentity {
                        workspace_id: workspace_id.clone(),
                        seed: 171_000,
                        control_sequence: controls.clone(),
                        platform: platform(),
                        cpu_count: cpu_count(),
                        rustc_version: rustc_version(),
                        profile: profile().to_owned(),
                        executable_sha256: executable_sha256.to_owned(),
                    },
                    warmup_count: WARMUP_COUNT,
                    measured_count: MEASURED_COUNT,
                    build: build.clone(),
                    admitted: true,
                    completions: 1,
                    duplicate_completions: 0,
                    orphaned_descendants,
                    latency_micros,
                });
            }
        }

        harness.shutdown_and_assert_all_owners_reaped();
        LatencyArm {
            records,
            samples_micros,
            payloads,
        }
    }
}

struct LatencyArm {
    records: Vec<ReloadBenchmarkRecord>,
    samples_micros: Vec<u64>,
    payloads: Vec<String>,
}

fn private_environment(privacy_sentinels: &[&str; PRIVACY_SENTINELS.len()]) -> String {
    [
        privacy_sentinels[1],
        privacy_sentinels[3],
        privacy_sentinels[4],
        privacy_sentinels[5],
        privacy_sentinels[6],
    ]
    .join(":")
}

fn private_request(
    request_index: u64,
    privacy_sentinels: &[&str; PRIVACY_SENTINELS.len()],
) -> serde_json::Value {
    json!({
        "payload": benchmark_payload(request_index),
        "request_body": privacy_sentinels[0],
        "workspace_path": privacy_sentinels[1],
        "file_content": privacy_sentinels[5],
        "hostname": privacy_sentinels[6],
    })
}

fn assert_activated_reload(response: &serde_json::Value, extension: &str) {
    assert_eq!(response["outcome"], "activated");
    assert_eq!(response["extension"], extension);
    assert_eq!(response["reason"], serde_json::Value::Null);
    assert_eq!(response["restart_required"], false);
    for field in [
        "active_build",
        "previous_build",
        "active_generation",
        "previous_generation",
    ] {
        assert!(
            response[field]
                .as_str()
                .is_some_and(|value| !value.is_empty()),
            "activated reload omitted {field}"
        );
    }
    assert_ne!(response["active_build"], response["previous_build"]);
    assert_ne!(
        response["active_generation"],
        response["previous_generation"]
    );
}

fn validate_unrelated_response(response: &serde_json::Value, expected_label: &str) {
    assert_eq!(response["build_label"], expected_label);
    assert!(
        response["completion_ordinal"]
            .as_u64()
            .is_some_and(|ordinal| ordinal > 0),
        "unrelated call omitted its structured completion ordinal"
    );
}

fn reload_build_identity(response: &serde_json::Value) -> ReloadBuildIdentity {
    let field = |name: &str| {
        response[name]
            .as_str()
            .unwrap_or_else(|| panic!("reload response omitted {name}"))
            .to_owned()
    };
    ReloadBuildIdentity {
        active_build: field("active_build"),
        previous_build: field("previous_build"),
        active_generation: field("active_generation"),
        previous_generation: field("previous_generation"),
    }
}

fn benchmark_identity(
    seed: u64,
    control_sequence: &[&str],
    executable_sha256: &str,
) -> BenchmarkIdentity {
    BenchmarkIdentity {
        workspace_id: opaque_workspace_id(seed, 0),
        seed,
        control_sequence: control_sequence
            .iter()
            .map(|control| (*control).to_owned())
            .collect(),
        platform: platform(),
        cpu_count: cpu_count(),
        rustc_version: rustc_version(),
        profile: profile().to_owned(),
        executable_sha256: executable_sha256.to_owned(),
    }
}

fn latency_control_sequence(block: usize, reload_enabled: bool) -> Vec<String> {
    let mut controls = vec![format!("block {block}")];
    controls.extend(
        if reload_enabled {
            RELOAD_BLOCK_CONTROL_SEQUENCE.as_slice()
        } else {
            BASELINE_BLOCK_CONTROL_SEQUENCE.as_slice()
        }
        .iter()
        .map(|control| (*control).to_owned()),
    );
    controls
}

fn latency_distribution(mut samples_micros: Vec<u64>) -> LatencyDistribution {
    samples_micros.sort_unstable();
    assert!(!samples_micros.is_empty(), "latency evidence is empty");
    let p95_index = (95 * samples_micros.len()).div_ceil(100) - 1;
    LatencyDistribution {
        p95_micros: samples_micros[p95_index],
        samples_micros,
    }
}

fn serialize_jsonl(records: &[ReloadBenchmarkRecord]) -> String {
    let mut evidence = String::new();
    for record in records {
        evidence.push_str(&serde_json::to_string(record).expect("benchmark record must serialize"));
        evidence.push('\n');
    }
    evidence
}

fn executable_sha256(path: &Path) -> String {
    let executable = fs::read(path).unwrap_or_else(|error| {
        panic!(
            "read the exact tower executable exercised by the benchmark at {}: {error}",
            path.display()
        )
    });
    hex_bytes(&Sha256::digest(executable))
}

fn process_executable_path(pid: u32) -> PathBuf {
    PathBuf::from(format!("/proc/{pid}/exe"))
}

fn rustc_version() -> String {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION
        .get_or_init(|| {
            let output = Command::new("rustc")
                .arg("--version")
                .output()
                .expect("run rustc --version");
            assert!(output.status.success(), "rustc --version failed");
            String::from_utf8(output.stdout)
                .expect("rustc version is UTF-8")
                .trim()
                .to_owned()
        })
        .clone()
}

fn platform() -> String {
    format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH)
}

fn cpu_count() -> usize {
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
}

fn profile() -> &'static str {
    if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    }
}

fn opaque_workspace_id(seed: u64, arm: u8) -> String {
    static RUN_COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is after the Unix epoch")
        .as_nanos();
    let digest = Sha256::digest(format!(
        "{seed}:{arm}:{}:{counter}:{timestamp}",
        std::process::id()
    ));
    format!("run-{}", hex_bytes(&digest[..16]))
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn elapsed_micros(started: Instant) -> u64 {
    started
        .elapsed()
        .as_micros()
        .try_into()
        .expect("benchmark duration exceeds u64 microseconds")
}

fn inspect_handover_processes(
    retired_owner: u32,
    retired_descendant: u32,
    active_owner: u32,
    active_descendant: u32,
) -> usize {
    wait_for_process_exit(retired_owner);
    wait_for_process_exit(retired_descendant);
    inspect_active_processes(active_owner, active_descendant)
}

fn inspect_active_processes(active_owner: u32, active_descendant: u32) -> usize {
    assert!(
        process_exists(active_owner),
        "active sidecar owner was reaped early"
    );
    usize::from(!process_exists(active_descendant))
        + usize::from(process_parent(active_descendant) != Some(active_owner))
}

fn wait_for_process_exit(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while process_exists(pid) {
        assert!(
            Instant::now() < deadline,
            "retired process {pid} remained alive while its replacement owner was inspected"
        );
        std::thread::yield_now();
    }
}

fn process_exists(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn process_parent(pid: u32) -> Option<u32> {
    fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("PPid:\t"))?
        .trim()
        .parse()
        .ok()
}

fn assert_complete_jsonl_evidence(records: &[ReloadBenchmarkRecord], evidence_jsonl: &str) {
    assert!(
        evidence_jsonl.ends_with('\n'),
        "every JSONL evidence record must be newline-delimited"
    );
    let lines = evidence_jsonl.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), records.len(), "every result must be reported");

    let expected_fields = BTreeSet::from([
        "scenario",
        "trial",
        "workspace_id",
        "seed",
        "control_sequence",
        "platform",
        "cpu_count",
        "rustc_version",
        "profile",
        "executable_sha256",
        "warmup_count",
        "measured_count",
        "active_build",
        "previous_build",
        "active_generation",
        "previous_generation",
        "admitted",
        "completions",
        "duplicate_completions",
        "orphaned_descendants",
        "latency_micros",
    ]);

    for (record, line) in records.iter().zip(lines) {
        let value: serde_json::Value = serde_json::from_str(line)
            .expect("benchmark evidence must be one JSON object per line");
        let object = value
            .as_object()
            .expect("benchmark evidence record must be a JSON object");
        let actual_fields = object.keys().map(String::as_str).collect::<BTreeSet<_>>();
        assert_eq!(actual_fields, expected_fields);
        assert_eq!(
            value,
            serde_json::to_value(record).expect("benchmark record must serialize")
        );
    }

    for sentinel in PRIVACY_SENTINELS {
        assert!(
            !evidence_jsonl.contains(sentinel),
            "benchmark evidence leaked private sentinel {sentinel}"
        );
    }
}

fn emit_jsonl_evidence(mut output: impl Write, evidence_jsonl: &str) {
    output
        .write_all(evidence_jsonl.as_bytes())
        .expect("benchmark evidence must be emitted to stdout");
    output
        .flush()
        .expect("benchmark evidence stdout must be flushed");
}

fn benchmark_payload(request_index: u64) -> String {
    request_index
        .to_le_bytes()
        .repeat(4)
        .into_iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn admit_after_matching_executable_digests<T>(
    baseline_digest: &str,
    reload_digest: &str,
    measure: impl FnOnce() -> T,
) -> Result<T, LatencyAdmissionError> {
    if baseline_digest != reload_digest {
        return Err(LatencyAdmissionError::ExecutableDigestMismatch {
            baseline_digest: baseline_digest.to_owned(),
            reload_digest: reload_digest.to_owned(),
        });
    }

    Ok(measure())
}

fn reject_zero_baseline_p95(
    baseline_p95_micros: u64,
    complete_evidence_jsonl: &str,
) -> Result<(), LatencyAdmissionError> {
    if baseline_p95_micros == 0 {
        return Err(LatencyAdmissionError::ZeroBaselineP95 {
            evidence_jsonl: complete_evidence_jsonl.to_owned(),
        });
    }

    Ok(())
}

fn latency_formula_report(comparison: &LatencyComparison) -> String {
    format!(
        "timer_unit=microseconds formula=ceil(0.95*n)-1 n={} baseline_p95={} reload_p95={} warmup_count={} measured_count={} baseline_samples={:?} reload_samples={:?}",
        MEASURED_COUNT,
        comparison.baseline.p95_micros,
        comparison.reload.p95_micros,
        WARMUP_COUNT,
        MEASURED_COUNT,
        comparison.baseline.samples_micros,
        comparison.reload.samples_micros,
    )
}

fn assert_reproducible_identity(record: &ReloadBenchmarkRecord) {
    assert!(!record.identity.workspace_id.is_empty());
    assert!(
        record
            .identity
            .workspace_id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '-')
    );
    assert_eq!(
        record.identity.platform,
        format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH)
    );
    assert!(record.identity.cpu_count > 0);
    assert!(record.identity.rustc_version.starts_with("rustc "));
    assert_eq!(record.identity.profile, "release");
    assert_eq!(record.identity.executable_sha256.len(), 64);
    assert!(
        record
            .identity
            .executable_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    );
    assert!(!record.build.active_build.is_empty());
    assert!(!record.build.previous_build.is_empty());
    assert!(!record.build.active_generation.is_empty());
    assert!(!record.build.previous_generation.is_empty());
}

#[test]
#[ignore = "operator-invoked reload stress gate"]
fn repeated_reload_preserves_exactly_once_and_cleanup() {
    let run = ReloadBenchmarkHarness::new().run_exactly_once_trials();

    assert_eq!(run.records.len(), TRIAL_COUNT);
    assert_complete_jsonl_evidence(&run.records, &run.evidence_jsonl);

    let mut workspace_ids = HashSet::with_capacity(TRIAL_COUNT);
    for (trial, record) in run.records.iter().enumerate() {
        assert_eq!(record.scenario, BenchmarkScenario::ExactlyOnce);
        assert_eq!(record.trial, trial);
        assert_eq!(record.identity.seed, 171_000 + trial as u64);
        assert_eq!(
            record.identity.control_sequence,
            EXACTLY_ONCE_CONTROL_SEQUENCE
        );
        assert!(workspace_ids.insert(record.identity.workspace_id.clone()));
        assert_reproducible_identity(record);
        assert_ne!(record.build.active_build, record.build.previous_build);
        assert_ne!(
            record.build.active_generation,
            record.build.previous_generation
        );
        assert!(record.admitted);
        assert_eq!(record.completions, 2);
        assert_eq!(record.duplicate_completions, 0);
        assert_eq!(record.orphaned_descendants, 0);
    }
}

#[test]
#[ignore = "operator-invoked reload latency gate"]
fn reload_keeps_unrelated_extension_latency_within_budget() {
    let comparison = ReloadBenchmarkHarness::new().run_latency_comparison();

    emit_jsonl_evidence(io::stdout().lock(), &comparison.evidence_jsonl);
    eprintln!("{}", latency_formula_report(&comparison));
    assert_eq!(comparison.baseline.samples_micros.len(), MEASURED_COUNT);
    assert_eq!(comparison.reload.samples_micros.len(), MEASURED_COUNT);
    assert!(comparison.baseline.samples_micros.is_sorted());
    assert!(comparison.reload.samples_micros.is_sorted());
    let p95_index = (95 * MEASURED_COUNT).div_ceil(100) - 1;
    assert_eq!(
        comparison.baseline.p95_micros,
        comparison.baseline.samples_micros[p95_index]
    );
    assert_eq!(
        comparison.reload.p95_micros,
        comparison.reload.samples_micros[p95_index]
    );
    reject_zero_baseline_p95(comparison.baseline.p95_micros, &comparison.evidence_jsonl)
        .expect("a zero baseline p95 is invalid evidence; complete samples are retained");

    let degradation = (comparison.reload.p95_micros as f64 - comparison.baseline.p95_micros as f64)
        / comparison.baseline.p95_micros as f64;
    assert!(
        degradation <= RELOAD_P95_DEGRADATION_LIMIT,
        "reload p95 degraded by {degradation:.6}; baseline_p95={} reload_p95={} baseline_samples={:?} reload_samples={:?}",
        comparison.baseline.p95_micros,
        comparison.reload.p95_micros,
        comparison.baseline.samples_micros,
        comparison.reload.samples_micros
    );

    assert_eq!(comparison.records.len(), 2 * MEASURED_COUNT);
    assert_complete_jsonl_evidence(&comparison.records, &comparison.evidence_jsonl);
    let (baseline_records, reload_records) = comparison.records.split_at(MEASURED_COUNT);
    let baseline_workspace_ids = baseline_records
        .iter()
        .map(|record| record.identity.workspace_id.as_str())
        .collect::<HashSet<_>>();
    let reload_workspace_ids = reload_records
        .iter()
        .map(|record| record.identity.workspace_id.as_str())
        .collect::<HashSet<_>>();
    assert_eq!(baseline_workspace_ids.len(), 1);
    assert_eq!(reload_workspace_ids.len(), 1);
    assert!(baseline_workspace_ids.is_disjoint(&reload_workspace_ids));

    let expected_payloads = (0..MEASURED_COUNT as u64)
        .map(benchmark_payload)
        .collect::<Vec<_>>();
    assert_eq!(comparison.baseline_payloads, expected_payloads);
    assert_eq!(comparison.reload_payloads, expected_payloads);

    let mut baseline_recorded_samples = baseline_records
        .iter()
        .map(|record| record.latency_micros)
        .collect::<Vec<_>>();
    let mut reload_recorded_samples = reload_records
        .iter()
        .map(|record| record.latency_micros)
        .collect::<Vec<_>>();
    baseline_recorded_samples.sort_unstable();
    reload_recorded_samples.sort_unstable();
    assert_eq!(
        baseline_recorded_samples,
        comparison.baseline.samples_micros
    );
    assert_eq!(reload_recorded_samples, comparison.reload.samples_micros);

    for (trial, (baseline, reload)) in baseline_records.iter().zip(reload_records).enumerate() {
        assert_eq!(
            baseline.scenario,
            BenchmarkScenario::UnrelatedExtensionLatencyBaseline
        );
        assert_eq!(
            reload.scenario,
            BenchmarkScenario::UnrelatedExtensionLatencyReload
        );
        assert_eq!(baseline.trial, trial);
        assert_eq!(reload.trial, trial);
        assert_eq!(baseline.identity.seed, 171_000);
        assert_eq!(reload.identity.seed, 171_000);
        assert_eq!(
            baseline.identity.control_sequence,
            latency_control_sequence(trial / 10, false)
        );
        assert_eq!(
            reload.identity.control_sequence,
            latency_control_sequence(trial / 10, true)
        );
        assert_eq!(
            baseline.identity.executable_sha256, reload.identity.executable_sha256,
            "executable digest mismatch must reject measurement admission"
        );
        assert_eq!(baseline.warmup_count, WARMUP_COUNT);
        assert_eq!(reload.warmup_count, WARMUP_COUNT);
        assert_eq!(baseline.measured_count, MEASURED_COUNT);
        assert_eq!(reload.measured_count, MEASURED_COUNT);
        assert!(baseline.admitted);
        assert!(reload.admitted);
        assert_eq!(baseline.completions, 1);
        assert_eq!(reload.completions, 1);
        assert_eq!(baseline.duplicate_completions, 0);
        assert_eq!(reload.duplicate_completions, 0);
        assert_eq!(baseline.orphaned_descendants, 0);
        assert_eq!(reload.orphaned_descendants, 0);
        assert_reproducible_identity(baseline);
        assert_reproducible_identity(reload);
    }
}

#[test]
fn latency_admission_rejects_mismatched_digest_before_measurement() {
    let mut measured = false;
    let result = admit_after_matching_executable_digests("a", "b", || {
        measured = true;
    });

    assert_eq!(
        result,
        Err(LatencyAdmissionError::ExecutableDigestMismatch {
            baseline_digest: "a".to_owned(),
            reload_digest: "b".to_owned(),
        })
    );
    assert!(
        !measured,
        "digest mismatch must reject before samples are admitted"
    );
}

#[test]
fn executable_digest_re_reads_the_selected_image() {
    let temp = tempfile::tempdir().expect("create executable digest fixture directory");
    let executable = temp.path().join("tower");
    fs::write(&executable, b"baseline image").expect("write baseline executable fixture");
    let baseline_digest = executable_sha256(&executable);

    fs::write(&executable, b"reload image").expect("replace executable fixture");
    let reload_digest = executable_sha256(&executable);

    assert_ne!(baseline_digest, reload_digest);
}

#[test]
fn latency_payload_uses_the_required_little_endian_fixed_width_derivation() {
    assert_eq!(
        benchmark_payload(0x0807_0605_0403_0201),
        "0102030405060708010203040506070801020304050607080102030405060708"
    );
    assert_eq!(benchmark_payload(0).len(), PAYLOAD_WIDTH);
}

#[test]
fn zero_baseline_p95_retains_complete_emitted_samples() {
    let evidence_jsonl = "{\"sample\":1}\n{\"sample\":2}\n";
    let mut captured_stdout = Vec::new();
    emit_jsonl_evidence(&mut captured_stdout, evidence_jsonl);

    assert_eq!(
        reject_zero_baseline_p95(0, evidence_jsonl),
        Err(LatencyAdmissionError::ZeroBaselineP95 {
            evidence_jsonl: evidence_jsonl.to_owned(),
        })
    );
    assert_eq!(
        String::from_utf8(captured_stdout).expect("captured output must remain UTF-8"),
        evidence_jsonl
    );
}
