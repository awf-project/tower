// Feature: 213
#![cfg(feature = "startup-test-hooks")]
#![forbid(unsafe_code)]

#[allow(dead_code)]
#[path = "support/process_binary.rs"]
mod process_binary;
#[allow(dead_code)]
#[path = "support/reconciliation_process.rs"]
mod reconciliation_process;

use std::collections::{BTreeSet, HashSet};
use std::fmt::Write as _;
use std::io::Read as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use core_engine::adapters::cli::GlobalOpts;
use core_engine::adapters::config::{TowerConfig, load};
use core_engine::adapters::daemon::engine::{
    EngineHandle, build_engine, build_engine_with_event_clock,
};
use core_engine::adapters::mcp::native_tools::NativeToolRegistry;
use core_engine::adapters::mcp::registry::ToolRegistry;
use core_engine::adapters::mcp::types::ToolError;
use core_engine::adapters::watcher::{WatchEvent, debounce::debounce_events};
use core_engine::adapters::workspace_event::{SledWorkspaceEventStore, SystemClock};
use core_engine::adapters::{RealFs, SledStorageAdapter};
use core_engine::domain::index::FileSearch;
use core_engine::domain::{
    ContentHash, EventCursor, EventId, EventKind, EventOrigin, HistoryGap, HistoryGapKind,
    RelativePath, ReplayOutcome, SubscriberId, Timestamp, WorkspaceEvent, WorkspaceEventDraft,
    WorkspaceId,
};
use core_engine::ports::{
    ExtensionHostPort, FileSystemPort, LatestPathState, PortError, SearchUseCase,
    WorkspaceEventClockPort, WorkspaceEventStorePort, WorkspaceEventUseCase,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use tempfile::tempdir;

fn workspace_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(std::path::Path::parent)
        .expect("core_engine is in the workspace")
        .to_path_buf()
}

fn selected_production_binary() -> std::path::PathBuf {
    process_binary::selected_binary("TOWER_PRODUCTION_BIN")
}

fn install_slow_start_extension(workspace: &std::path::Path) {
    let extension_dir = workspace.join(".tower/extensions/slow_start");
    std::fs::create_dir_all(&extension_dir).expect("create slow-start extension directory");
    let binary = workspace_root().join("target/debug/slow_start_extension");
    let manifest = std::fs::read_to_string(
        workspace_root().join("extensions/fixtures/slow_start/extension.toml"),
    )
    .expect("read slow-start manifest");
    let command = format!(
        "command = [\"{}\"]",
        binary.to_string_lossy().replace('\\', "\\\\")
    );
    let manifest = manifest
        .lines()
        .map(|line| {
            if line.trim_start().starts_with("command") {
                &command
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(extension_dir.join("extension.toml"), manifest)
        .expect("write slow-start manifest");
}

fn slow_start_process_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

async fn await_watcher_path(
    connection: &mut tokio::net::UnixStream,
    id: u64,
    path: &str,
    present: bool,
    deadline: Instant,
) {
    use core_engine::adapters::daemon::wire::{read_line_capped, write_line};

    let request = json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": {"name": "tower_find_file", "arguments": {"query": path}}
    })
    .to_string();
    tokio::time::timeout(deadline.saturating_duration_since(Instant::now()), async {
        loop {
            write_line(connection, &request)
                .await
                .expect("query watcher index");
            let response = read_line_capped(connection, 1 << 20)
                .await
                .expect("read watcher response")
                .expect("watcher connection closed");
            let response: serde_json::Value = serde_json::from_str(&response).unwrap();
            let data: serde_json::Value = serde_json::from_str(
                response["result"]["content"][0]["text"]
                    .as_str()
                    .expect("indexed path response"),
            )
            .unwrap();
            let indexed = data["paths"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry == path);
            if indexed == present {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("watcher did not publish expected indexed state");
}

#[derive(Debug)]
struct MutableClock(AtomicU64);

impl MutableClock {
    fn new(now: u64) -> Self {
        Self(AtomicU64::new(now))
    }

    fn set(&self, now: u64) {
        self.0.store(now, Ordering::SeqCst);
    }
}

impl WorkspaceEventClockPort for MutableClock {
    fn now_utc(&self) -> Timestamp {
        Timestamp(self.0.load(Ordering::SeqCst))
    }
}

fn opts(root: &std::path::Path) -> GlobalOpts {
    GlobalOpts {
        workspace_dir: Some(root.to_path_buf()),
        extensions_dir: None,
    }
}

fn configured(
    root: &std::path::Path,
    retained: u64,
    subscribers: u64,
    inactivity: u64,
) -> TowerConfig {
    std::fs::create_dir_all(root.join(".tower")).unwrap();
    std::fs::write(
        root.join(".tower/config.toml"),
        format!(
            "[workspace_events]\nmax_retained_events = {retained}\nmax_subscribers = {subscribers}\nsubscriber_inactivity_secs = {inactivity}\n"
        ),
    )
    .unwrap();
    load(root).expect("load workspace event configuration")
}

fn registry(handle: &EngineHandle) -> NativeToolRegistry {
    NativeToolRegistry::new(Arc::clone(&handle.state))
}

fn build_normal_engine(root: &std::path::Path) -> EngineHandle {
    let config = load(root).expect("load normal daemon configuration");
    build_engine(&opts(root), config).expect("build normal daemon engine")
}

fn teardown_engine(
    registry: NativeToolRegistry,
    use_case: Arc<dyn WorkspaceEventUseCase + Send + Sync>,
    handle: EngineHandle,
) {
    drop(registry);
    drop(use_case);
    drop(handle);
}

fn wait_for_watcher(handle: EngineHandle, operation: &'static str) -> EngineHandle {
    let (result_tx, result_rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let result = handle._watcher.barrier().map_err(|_| ());
        let _ = result_tx.send((handle, result));
    });

    let deadline = Instant::now() + Duration::from_secs(10);
    let timeout = deadline.saturating_duration_since(Instant::now());
    let (handle, result) = result_rx.recv_timeout(timeout).expect(operation);
    result.expect(operation);
    handle
}

fn call(registry: &mut NativeToolRegistry, name: &str, arguments: serde_json::Value) {
    registry
        .call(name, arguments, &core_engine::domain::NeverCancelled)
        .map_err(|_| ())
        .expect("workspace event scenario operation failed");
}

fn require_page(outcome: ReplayOutcome) -> core_engine::domain::ReplayPage {
    match outcome {
        ReplayOutcome::Page(page) => Ok(page),
        ReplayOutcome::Gap(gap) => Err(gap),
    }
    .expect("expected a replay page")
}

fn replay_page(
    use_case: &dyn WorkspaceEventUseCase,
    workspace_id: &WorkspaceId,
    subscriber_id: &SubscriberId,
    after: Option<EventCursor>,
) -> (Vec<WorkspaceEvent>, Option<EventCursor>) {
    let page = require_page(
        use_case
            .replay(workspace_id, subscriber_id, after, 1_000)
            .expect("replay workspace events"),
    );
    (page.events, page.next_cursor)
}

fn assert_complete_events(expected: &[WorkspaceEvent], actual: &[WorkspaceEvent]) {
    assert_eq!(actual.len(), expected.len());
    for (position, (expected, actual)) in expected.iter().zip(actual).enumerate() {
        assert_eq!(actual.id, expected.id, "event id at position {position}");
        assert_eq!(
            actual.workspace_id, expected.workspace_id,
            "event workspace id at position {position}"
        );
        assert_eq!(
            actual.cursor, expected.cursor,
            "event cursor at position {position}"
        );
        assert_eq!(
            actual.kind, expected.kind,
            "event kind at position {position}"
        );
        assert!(
            actual.path == expected.path,
            "event path at position {position}"
        );
        assert_eq!(
            actual.version, expected.version,
            "event version at position {position}"
        );
        assert_eq!(
            actual.timestamp, expected.timestamp,
            "event timestamp at position {position}"
        );
        assert_eq!(
            actual.origin, expected.origin,
            "event origin at position {position}"
        );
    }
}

fn wait_for_event_count(
    mut handle: EngineHandle,
    use_case: &dyn WorkspaceEventUseCase,
    workspace_id: &WorkspaceId,
    subscriber_id: &SubscriberId,
    expected: usize,
    operation: &'static str,
) -> (EngineHandle, Vec<WorkspaceEvent>) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (result_tx, result_rx) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let result = handle._watcher.barrier().map_err(|_| ());
            let _ = result_tx.send((handle, result));
        });
        let timeout = deadline.saturating_duration_since(Instant::now());
        let (returned_handle, result) = result_rx.recv_timeout(timeout).expect(operation);
        handle = returned_handle;
        result.expect(operation);
        let replayed = replay_page(use_case, workspace_id, subscriber_id, None).0;
        if replayed.len() >= expected {
            return (handle, replayed);
        }
        assert!(Instant::now() < deadline, "{operation} timed out");
        thread::sleep(Duration::from_millis(10));
    }
}

fn workspace_id(root: &std::path::Path) -> WorkspaceId {
    let canonical = root.canonicalize().unwrap();
    let digest = Sha256::digest(canonical.as_os_str().as_encoded_bytes());
    let mut encoded = String::with_capacity(64);
    for byte in digest {
        write!(&mut encoded, "{byte:02x}").unwrap();
    }
    WorkspaceId::new(encoded).unwrap()
}

fn events(
    use_case: &dyn WorkspaceEventUseCase,
    workspace_id: &WorkspaceId,
    subscriber_id: &SubscriberId,
) -> Vec<core_engine::domain::WorkspaceEvent> {
    replay_page(use_case, workspace_id, subscriber_id, None).0
}

#[test]
fn tower_write_and_watcher_echo_produce_one_logical_event() {
    let directory = tempdir().unwrap();
    let workspace_id = workspace_id(directory.path());
    let mut handle = wait_for_watcher(build_normal_engine(directory.path()), "echo readiness");
    let use_case = handle.workspace_event_use_case();
    let subscriber_id = SubscriberId::new("watcher-echo".to_owned()).unwrap();
    use_case
        .register_subscriber(&workspace_id, subscriber_id.clone(), None)
        .unwrap();
    let mut tools = registry(&handle);
    for iteration in 0..100 {
        call(
            &mut tools,
            "tower_create_file",
            json!({"path":format!("echo-{iteration}.txt"), "content":format!("value-{iteration}")}),
        );
        handle = wait_for_watcher(handle, "watcher echo");
    }
    // A worker barrier alone cannot prove OS notifications have arrived.
    std::fs::write(directory.path().join("watcher-sentinel.txt"), b"observed").unwrap();
    let (handle, mut replayed) = wait_for_event_count(
        handle,
        &*use_case,
        &workspace_id,
        &subscriber_id,
        101,
        "watcher sentinel",
    );
    let sentinel = replayed.pop().unwrap();
    assert!(sentinel.path.as_str() == "watcher-sentinel.txt");
    assert_eq!(sentinel.origin, EventOrigin::ExternalWatcher);
    assert_eq!(replayed.len(), 100);
    assert_eq!(
        replayed
            .iter()
            .map(|event| event.cursor)
            .collect::<std::collections::BTreeSet<EventCursor>>()
            .len(),
        100,
        "every watcher-ready mutation must allocate a distinct cursor"
    );
    for (iteration, event) in replayed.iter().enumerate() {
        assert_eq!(
            event.path,
            RelativePath::new(format!("echo-{iteration}.txt"))
        );
        assert_eq!(event.kind, EventKind::Created);
        assert_eq!(event.origin, EventOrigin::TowerMutation);
        assert_eq!(
            event.version,
            Some(ContentHash::new(
                Sha256::digest(format!("value-{iteration}")).into()
            ))
        );
    }
    teardown_engine(tools, use_case, handle);
}

#[test]
fn committed_workspace_changes_are_replayed_after_restart() {
    let directory = tempdir().unwrap();
    let workspace_id = workspace_id(directory.path());
    let first_subscriber = SubscriberId::new("restart-first".to_owned()).unwrap();
    let second_subscriber = SubscriberId::new("restart-second".to_owned()).unwrap();

    let (before_restart, starting_cursor, first_acknowledgement, second_acknowledgement) = {
        let mut handle = wait_for_watcher(
            build_normal_engine(directory.path()),
            "restart scenario watcher readiness",
        );
        let use_case = handle.workspace_event_use_case();
        let first_start = use_case
            .register_subscriber(&workspace_id, first_subscriber.clone(), None)
            .unwrap();
        let second_start = use_case
            .register_subscriber(&workspace_id, second_subscriber.clone(), None)
            .unwrap();
        assert_eq!(first_start.delivered_cursor, second_start.delivered_cursor);
        assert_eq!(
            first_start.acknowledged_cursor,
            second_start.acknowledged_cursor
        );
        let starting_cursor = first_start.delivered_cursor;
        let mut registry = registry(&handle);
        call(
            &mut registry,
            "tower_create_file",
            json!({"path":"a.txt","content":"alpha alpha"}),
        );
        call(
            &mut registry,
            "tower_edit_range",
            json!({"path":"a.txt","start_byte":0,"end_byte":1,"replacement":"A"}),
        );
        call(
            &mut registry,
            "tower_global_replace",
            json!({"target":"alpha","replacement":"omega"}),
        );
        call(&mut registry, "tower_delete_file", json!({"path":"a.txt"}));
        call(
            &mut registry,
            "tower_create_file",
            json!({"path":"a.txt","content":"recreated"}),
        );
        handle = wait_for_watcher(handle, "restart scenario mutation observation");
        let first = replay_page(
            &*use_case,
            &workspace_id,
            &first_subscriber,
            starting_cursor,
        )
        .0;
        let second = replay_page(
            &*use_case,
            &workspace_id,
            &second_subscriber,
            starting_cursor,
        )
        .0;
        assert_complete_events(&first, &second);
        assert_eq!(first.len(), 5);
        assert_eq!(
            first.iter().map(|event| event.kind).collect::<Vec<_>>(),
            vec![
                EventKind::Created,
                EventKind::Updated,
                EventKind::Updated,
                EventKind::Deleted,
                EventKind::Created,
            ]
        );
        assert!(first.iter().all(|event| {
            event.path == RelativePath::new("a.txt") && event.origin == EventOrigin::TowerMutation
        }));
        assert!(first[..3].iter().all(|event| event.version.is_some()));
        assert!(first[3].version.is_none());
        assert_eq!(
            first[4].version,
            Some(ContentHash::new(Sha256::digest(b"recreated").into()))
        );
        assert_eq!(
            first
                .iter()
                .map(|event| &event.id)
                .collect::<HashSet<_>>()
                .len(),
            5
        );
        for (index, event) in first.iter().enumerate() {
            assert_eq!(event.cursor, EventCursor::new(index as u64 + 1).unwrap());
        }
        assert_ne!(first[1].version, first[2].version);
        let first_checkpoint = use_case
            .acknowledge(&workspace_id, &first_subscriber, first[1].cursor)
            .unwrap();
        let second_checkpoint = use_case
            .acknowledge(&workspace_id, &second_subscriber, first[3].cursor)
            .unwrap();
        assert_eq!(first_checkpoint.delivered_cursor, Some(first[4].cursor));
        assert_eq!(first_checkpoint.acknowledged_cursor, Some(first[1].cursor));
        assert_eq!(second_checkpoint.delivered_cursor, Some(first[4].cursor));
        assert_eq!(second_checkpoint.acknowledged_cursor, Some(first[3].cursor));
        let first_acknowledgement = first_checkpoint.acknowledged_cursor.unwrap();
        let second_acknowledgement = second_checkpoint.acknowledged_cursor.unwrap();
        teardown_engine(registry, use_case, handle);
        (
            first,
            starting_cursor,
            first_acknowledgement,
            second_acknowledgement,
        )
    };

    let restarted = build_normal_engine(directory.path());
    let use_case = restarted.workspace_event_use_case();
    let earlier_cursor = EventCursor::new(1).unwrap();
    let persisted_first = use_case
        .acknowledge(&workspace_id, &first_subscriber, earlier_cursor)
        .unwrap();
    let persisted_second = use_case
        .acknowledge(&workspace_id, &second_subscriber, earlier_cursor)
        .unwrap();
    assert_eq!(
        persisted_first.delivered_cursor,
        Some(before_restart[4].cursor)
    );
    assert_eq!(
        persisted_first.acknowledged_cursor,
        Some(first_acknowledgement)
    );
    assert_eq!(
        persisted_second.delivered_cursor,
        Some(before_restart[4].cursor)
    );
    assert_eq!(
        persisted_second.acknowledged_cursor,
        Some(second_acknowledgement)
    );
    assert_ne!(
        persisted_first.acknowledged_cursor,
        persisted_second.acknowledged_cursor
    );

    for (subscriber, acknowledged, expected_suffix) in [
        (
            &first_subscriber,
            first_acknowledgement,
            &before_restart[2..],
        ),
        (
            &second_subscriber,
            second_acknowledgement,
            &before_restart[4..],
        ),
    ] {
        let replayed = replay_page(&*use_case, &workspace_id, subscriber, starting_cursor).0;
        assert_complete_events(&before_restart, &replayed);
        let suffix = replay_page(&*use_case, &workspace_id, subscriber, Some(acknowledged)).0;
        assert_complete_events(expected_suffix, &suffix);
        let checkpoint = use_case
            .acknowledge(&workspace_id, subscriber, earlier_cursor)
            .unwrap();
        assert_eq!(checkpoint.delivered_cursor, Some(before_restart[4].cursor));
        assert_eq!(checkpoint.acknowledged_cursor, Some(acknowledged));
    }
    teardown_engine(registry(&restarted), use_case, restarted);
}

#[test]
fn distinct_edits_and_delete_recreate_cycles_remain_observable() {
    let directory = tempdir().unwrap();
    let workspace_id = workspace_id(directory.path());
    let subscriber = SubscriberId::new("lifecycle".to_owned()).unwrap();
    let (before_restart, starting_cursor) = {
        let mut handle = wait_for_watcher(
            build_normal_engine(directory.path()),
            "lifecycle scenario watcher readiness",
        );
        let use_case = handle.workspace_event_use_case();
        let starting_cursor = use_case
            .register_subscriber(&workspace_id, subscriber.clone(), None)
            .unwrap()
            .delivered_cursor;
        let mut tools = registry(&handle);
        call(
            &mut tools,
            "tower_create_file",
            json!({"path":"lifecycle.txt","content":"one"}),
        );
        handle = wait_for_watcher(handle, "lifecycle scenario create observation");
        call(
            &mut tools,
            "tower_edit_range",
            json!({"path":"lifecycle.txt","start_byte":0,"end_byte":3,"replacement":"two"}),
        );
        handle = wait_for_watcher(handle, "lifecycle scenario first edit observation");
        call(
            &mut tools,
            "tower_edit_range",
            json!({"path":"lifecycle.txt","start_byte":0,"end_byte":3,"replacement":"three"}),
        );
        handle = wait_for_watcher(handle, "lifecycle scenario second edit observation");
        call(
            &mut tools,
            "tower_delete_file",
            json!({"path":"lifecycle.txt"}),
        );
        call(
            &mut tools,
            "tower_create_file",
            json!({"path":"lifecycle.txt","content":"recreated"}),
        );
        handle = wait_for_watcher(handle, "lifecycle scenario delete and recreate observation");

        // OS delivery can split the burst across batches, so exercise the combined echo explicitly.
        let path = directory.path().join("lifecycle.txt");
        let notifications = debounce_events(vec![
            WatchEvent::Delete(path.clone()),
            WatchEvent::Create(path),
        ]);
        let [WatchEvent::Create(path)] = notifications.as_slice() else {
            panic!("expected a single coalesced create notification");
        };
        let version = ContentHash::new(Sha256::digest(std::fs::read(path).unwrap()).into());
        let echo = WorkspaceEventDraft::new(
            EventKind::Created,
            RelativePath::new("lifecycle.txt"),
            Some(version),
            SystemClock::new().now_utc(),
            EventOrigin::ExternalWatcher,
        )
        .unwrap();
        assert!(matches!(use_case.record(&workspace_id, echo), Ok(None)));
        let replayed = replay_page(&*use_case, &workspace_id, &subscriber, starting_cursor).0;
        assert_eq!(
            replayed.iter().map(|event| event.kind).collect::<Vec<_>>(),
            vec![
                EventKind::Created,
                EventKind::Updated,
                EventKind::Updated,
                EventKind::Deleted,
                EventKind::Created,
            ]
        );
        assert_eq!(
            replayed
                .iter()
                .map(|event| event.cursor)
                .collect::<BTreeSet<_>>()
                .len(),
            replayed.len()
        );
        assert_ne!(replayed[1].version, replayed[2].version);
        assert!(replayed[..3].iter().all(|event| event.version.is_some()));
        assert!(replayed[3].version.is_none());
        assert_eq!(replayed[4].version, Some(version));
        assert!(
            replayed
                .iter()
                .all(|event| event.origin == EventOrigin::TowerMutation)
        );
        for (index, event) in replayed.iter().enumerate() {
            assert_eq!(event.cursor, EventCursor::new(index as u64 + 1).unwrap());
        }
        teardown_engine(tools, use_case, handle);
        (replayed, starting_cursor)
    };

    let reopened = build_normal_engine(directory.path());
    let reopened_use_case = reopened.workspace_event_use_case();
    let after_restart = replay_page(
        &*reopened_use_case,
        &workspace_id,
        &subscriber,
        starting_cursor,
    )
    .0;
    assert_complete_events(&before_restart, &after_restart);
    teardown_engine(registry(&reopened), reopened_use_case, reopened);
}

#[test]
fn external_create_update_and_delete_are_replayed_with_watcher_origin() {
    // stderr redirection is process-wide. Other engine tests also start daemons.
    const CHILD: &str = "TOWER_WATCHER_DIAGNOSTICS_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "external_create_update_and_delete_are_replayed_with_watcher_origin",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    const CONTENT: &str = "CONTENT_SENTINEL_83D6";
    const DIFF: &str = "DIFF_SENTINEL_75A1";
    const CREDENTIAL: &str = "CREDENTIAL_SENTINEL_616B";
    const TOKEN: &str = "TOKEN_SENTINEL_93F2";
    let directory = tempdir().unwrap();
    std::fs::write(directory.path().join(".towerignore"), b"").unwrap();
    let mut options = opts(directory.path());
    options.extensions_dir = Some(directory.path().join(".tower/extensions-empty"));
    let workspace_id = workspace_id(directory.path());
    let subscriber = SubscriberId::new("external-watcher".to_owned()).unwrap();
    let relative_path = RelativePath::new("external.txt");
    let _capture_guard = core_engine::test_support::STDERR_CAPTURE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut captured_stderr = gag::BufferRedirect::stderr().expect("capture scoped diagnostics");
    let (replayed, expected_checkpoint) = {
        let mut handle = wait_for_watcher(
            build_engine(&options, TowerConfig::default()).unwrap(),
            "external watcher readiness",
        );
        let use_case = handle.workspace_event_use_case();
        let registered = use_case
            .register_subscriber(&workspace_id, subscriber.clone(), None)
            .unwrap();
        let starting_cursor = registered.delivered_cursor;
        let path = directory.path().join("external.txt");
        let created_content = format!("{CONTENT} {CREDENTIAL}");
        let updated_content = format!("{DIFF} {TOKEN}");
        std::fs::write(&path, &created_content).unwrap();
        let (returned_handle, first) = wait_for_event_count(
            handle,
            &*use_case,
            &workspace_id,
            &subscriber,
            1,
            "external create observation",
        );
        handle = returned_handle;
        assert_eq!(first.len(), 1);
        std::fs::write(&path, &updated_content).unwrap();
        let (returned_handle, second) = wait_for_event_count(
            handle,
            &*use_case,
            &workspace_id,
            &subscriber,
            2,
            "external update observation",
        );
        handle = returned_handle;
        assert_eq!(second.len(), 2);
        std::fs::remove_file(&path).unwrap();
        let (returned_handle, events) = wait_for_event_count(
            handle,
            &*use_case,
            &workspace_id,
            &subscriber,
            3,
            "external delete observation",
        );
        handle = returned_handle;
        assert_eq!(events.len(), 3);
        let first_cursor = starting_cursor.map_or(EventCursor::new(1).unwrap(), |cursor| {
            cursor.checked_next().unwrap()
        });
        let second_cursor = first_cursor.checked_next().unwrap();
        let third_cursor = second_cursor.checked_next().unwrap();
        assert_eq!(
            events.iter().map(|event| event.kind).collect::<Vec<_>>(),
            vec![EventKind::Created, EventKind::Updated, EventKind::Deleted]
        );
        assert_eq!(
            events.iter().map(|event| event.cursor).collect::<Vec<_>>(),
            vec![first_cursor, second_cursor, third_cursor]
        );
        assert_eq!(
            events
                .iter()
                .map(|event| &event.workspace_id)
                .collect::<Vec<_>>(),
            vec![&workspace_id, &workspace_id, &workspace_id]
        );
        assert_eq!(
            events
                .iter()
                .map(|event| event.id.clone())
                .collect::<Vec<_>>(),
            vec![
                EventId::derive(&workspace_id, first_cursor),
                EventId::derive(&workspace_id, second_cursor),
                EventId::derive(&workspace_id, third_cursor),
            ]
        );
        assert!(events.iter().all(|event| event.path == relative_path));
        assert_eq!(
            events.iter().map(|event| event.version).collect::<Vec<_>>(),
            vec![
                Some(ContentHash::new(
                    Sha256::digest(created_content.as_bytes()).into()
                )),
                Some(ContentHash::new(
                    Sha256::digest(updated_content.as_bytes()).into()
                )),
                None,
            ]
        );
        assert!(events.iter().all(|event| event.timestamp.0 > 0));
        assert!(
            events
                .windows(2)
                .all(|pair| pair[0].timestamp.0 <= pair[1].timestamp.0)
        );
        assert!(
            events
                .iter()
                .all(|event| event.origin == EventOrigin::ExternalWatcher)
        );

        let serialized_before_reopen =
            format!("{} {events:?}", serde_json::to_string(&events).unwrap());
        for sentinel in [CONTENT, DIFF, CREDENTIAL, TOKEN] {
            assert!(!serialized_before_reopen.contains(sentinel));
        }

        let expected_checkpoint = use_case
            .acknowledge(&workspace_id, &subscriber, third_cursor)
            .expect("acknowledge delivered watcher event");
        let registry = registry(&handle);
        teardown_engine(registry, use_case, handle);
        (events, expected_checkpoint)
    };

    let (storage, _, _) = SledStorageAdapter::open(&directory.path().join(".tower/db")).unwrap();
    let event_store = Arc::new(SledWorkspaceEventStore::new(storage.shared_database()).unwrap());
    let stored_before_rejected_acknowledgement = event_store.snapshot_event_tree().unwrap();
    let checkpoint_before_rejected_acknowledgement = event_store
        .checkpoint(&workspace_id, &subscriber)
        .unwrap()
        .expect("subscriber checkpoint persists before rejected acknowledgement");
    drop(event_store);
    drop(storage);
    let handle = build_engine(&options, load(directory.path()).unwrap()).unwrap();
    let rejected_acknowledgement_use_case = handle.workspace_event_use_case();
    let requested = replayed[2].cursor.checked_next().unwrap();
    let error = rejected_acknowledgement_use_case
        .acknowledge(&workspace_id, &subscriber, requested)
        .expect_err("acknowledgement beyond delivery must fail");
    assert_eq!(
        error,
        core_engine::ports::WorkspaceEventServiceError::AcknowledgementBeyondDelivered {
            requested,
            delivered: Some(replayed[2].cursor),
        }
    );
    let rendered = format!("{error} {error:?}");
    for sentinel in [CONTENT, DIFF, CREDENTIAL, TOKEN] {
        assert!(!rendered.contains(sentinel));
    }
    drop(rejected_acknowledgement_use_case);
    drop(handle);
    let event_store = crash_store(directory.path());
    let stored = event_store.snapshot_event_tree().unwrap();
    assert_eq!(stored, stored_before_rejected_acknowledgement);
    assert_eq!(
        event_store
            .checkpoint(&workspace_id, &subscriber)
            .unwrap()
            .expect("subscriber checkpoint persists after rejected acknowledgement"),
        checkpoint_before_rejected_acknowledgement
    );
    assert_eq!(
        stored.len(),
        1,
        "one canonical workspace-event state record"
    );
    assert_eq!(
        event_store
            .replay_events(
                &workspace_id,
                None,
                std::num::NonZeroUsize::new(1_000).unwrap(),
            )
            .unwrap(),
        replayed
    );
    assert_eq!(
        event_store.head_cursor(&workspace_id).unwrap(),
        Some(replayed[2].cursor)
    );
    assert_eq!(
        event_store.oldest_available_cursor(&workspace_id).unwrap(),
        Some(replayed[0].cursor)
    );
    assert_eq!(
        event_store
            .latest_path_state(&workspace_id, &relative_path)
            .unwrap(),
        Some(LatestPathState {
            kind: EventKind::Deleted,
            version: None,
            cursor: replayed[2].cursor,
        })
    );
    let stored_checkpoint = event_store
        .checkpoint(&workspace_id, &subscriber)
        .unwrap()
        .expect("subscriber checkpoint persists");
    assert_eq!(
        stored_checkpoint.workspace_id,
        expected_checkpoint.workspace_id
    );
    assert_eq!(
        stored_checkpoint.subscriber_id,
        expected_checkpoint.subscriber_id
    );
    assert_eq!(
        stored_checkpoint.delivered_cursor,
        expected_checkpoint.delivered_cursor
    );
    assert_eq!(
        stored_checkpoint.acknowledged_cursor,
        expected_checkpoint.acknowledged_cursor
    );
    assert_eq!(
        stored_checkpoint.last_activity,
        expected_checkpoint.last_activity
    );
    let mut stored_bytes = Vec::new();
    for (key, value) in &stored {
        stored_bytes.extend(key);
        stored_bytes.extend(value);
    }
    let stored_text = String::from_utf8_lossy(&stored_bytes);
    for sentinel in [CONTENT, DIFF, CREDENTIAL, TOKEN] {
        assert!(!stored_text.contains(sentinel));
    }
    drop(event_store);

    let reopened = build_engine(&options, TowerConfig::default()).unwrap();
    let reopened_events = replay_page(
        &*reopened.workspace_event_use_case(),
        &workspace_id,
        &subscriber,
        None,
    )
    .0;
    assert_complete_events(&replayed, &reopened_events);
    let serialized = format!(
        "{} {reopened_events:?}",
        serde_json::to_string(&reopened_events).unwrap()
    );
    for sentinel in [CONTENT, DIFF, CREDENTIAL, TOKEN] {
        assert!(!serialized.contains(sentinel));
    }
    drop(reopened);

    let mut diagnostics = String::new();
    captured_stderr
        .read_to_string(&mut diagnostics)
        .expect("read scoped diagnostics");
    assert!(
        diagnostics.lines().all(|line| matches!(
            line,
            "tower: reconciled index — 0 added, 0 removed, 0 unchanged"
                | "tower: filesystem watcher active"
        )),
        "scoped watcher scenario diagnostics must use the metadata-only allowlist"
    );
}

struct FanoutMarker(std::path::PathBuf);

impl ExtensionHostPort for FanoutMarker {
    fn on_file_indexed(&self, _id: core_engine::domain::FileId, _path: &RelativePath) {
        std::fs::write(&self.0, b"indexed").unwrap();
    }

    fn on_file_changed(&self, _id: core_engine::domain::FileId, _path: &RelativePath) {
        std::fs::write(&self.0, b"changed").unwrap();
    }

    fn on_file_deleted(&self, _path: &RelativePath) {
        std::fs::write(&self.0, b"deleted").unwrap();
    }

    fn declared_tools(
        &self,
    ) -> Vec<(
        core_engine::domain::ExtensionId,
        extension_protocol::ToolDecl,
    )> {
        Vec::new()
    }

    fn invoke(
        &self,
        name: &str,
        _params: serde_json::Value,
        _cancellation: &dyn core_engine::domain::CancellationSignal,
    ) -> Result<serde_json::Value, core_engine::domain::InvokeError> {
        Err(core_engine::domain::InvokeError::ToolNotFound(
            name.to_owned(),
        ))
    }
}

const CRASH_HELPER: &str = "committed_event_crash_process_helper";

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CrashEvidence {
    starting_cursor: Option<EventCursor>,
    head: EventCursor,
    delivered_cursor: EventCursor,
    acknowledged_cursor: Option<EventCursor>,
    events: Vec<CrashEvent>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CrashEvent {
    id: String,
    cursor: EventCursor,
    kind: EventKind,
    path: RelativePath,
    version: Option<ContentHash>,
    timestamp: Timestamp,
    origin: EventOrigin,
}

fn read_evidence(bytes: &[u8], workspace_id: &WorkspaceId) -> CrashEvidence {
    let evidence: CrashEvidence = serde_json::from_slice(bytes).unwrap();
    assert_eq!(evidence.delivered_cursor, evidence.head);
    assert_eq!(evidence.acknowledged_cursor, evidence.starting_cursor);
    for event in &evidence.events {
        assert_eq!(
            EventId::derive(workspace_id, event.cursor).as_str(),
            event.id
        );
    }
    evidence
}

impl CrashEvidence {
    fn assert_persisted(
        &self,
        workspace: &std::path::Path,
        workspace_id: &WorkspaceId,
        subscriber: &SubscriberId,
    ) {
        let store = crash_store(workspace);
        assert_eq!(store.head_cursor(workspace_id).unwrap(), Some(self.head));
        let checkpoint = store.checkpoint(workspace_id, subscriber).unwrap().unwrap();
        assert_eq!(checkpoint.delivered_cursor, Some(self.delivered_cursor));
        assert_eq!(checkpoint.acknowledged_cursor, self.acknowledged_cursor);
    }

    fn page(&self, workspace_id: &WorkspaceId) -> core_engine::domain::ReplayPage {
        let events = self
            .events
            .iter()
            .map(|event| WorkspaceEvent {
                workspace_id: workspace_id.clone(),
                id: EventId::derive(workspace_id, event.cursor),
                cursor: event.cursor,
                kind: event.kind,
                path: event.path.clone(),
                version: event.version,
                timestamp: event.timestamp,
                origin: event.origin,
            })
            .collect();
        core_engine::domain::ReplayPage {
            events,
            requested_after: self.starting_cursor,
            next_cursor: Some(self.head),
            has_more: false,
        }
    }
}

fn crash_subscriber() -> SubscriberId {
    SubscriberId::new("crash-process".to_owned()).unwrap()
}

fn crash_page(
    use_case: &dyn WorkspaceEventUseCase,
    workspace_id: &WorkspaceId,
    subscriber: &SubscriberId,
    after: Option<EventCursor>,
) -> core_engine::domain::ReplayPage {
    let page = require_page(
        use_case
            .replay(workspace_id, subscriber, after, 1_000)
            .unwrap(),
    );
    assert_eq!(page.requested_after, after);
    assert!(!page.has_more);
    page
}

fn assert_mutations(events: &[WorkspaceEvent], starting_cursor: Option<EventCursor>) {
    assert_eq!(events.len(), 3);
    let mut cursor = starting_cursor;
    let mut ids = HashSet::new();
    for (event, kind) in
        events
            .iter()
            .zip([EventKind::Created, EventKind::Updated, EventKind::Deleted])
    {
        assert_eq!(event.kind, kind);
        assert_eq!(event.origin, EventOrigin::TowerMutation);
        assert_eq!(event.path, RelativePath::new("crash.txt"));
        assert_eq!(event.version.is_some(), kind != EventKind::Deleted);
        assert!(ids.insert(&event.id));
        cursor = Some(match cursor {
            Some(previous) => previous.checked_next().unwrap(),
            None => EventCursor::new(1).unwrap(),
        });
        assert_eq!(Some(event.cursor), cursor);
        assert_eq!(event.id, EventId::derive(&event.workspace_id, event.cursor));
    }
}

#[test]
#[ignore = "invoked as an isolated process by the crash-boundary scenarios"]
fn committed_event_crash_process_helper() {
    let workspace =
        std::path::PathBuf::from(std::env::var_os("TOWER_TEST_WORKSPACE").expect("test workspace"));
    let control = std::path::PathBuf::from(
        std::env::var_os("TOWER_EVENT_CONTROL_DIR").expect("separate control directory"),
    )
    .canonicalize()
    .unwrap();
    assert!(control.is_dir() && !control.starts_with(workspace.canonicalize().unwrap()));
    assert!(std::fs::read_dir(&control).unwrap().next().is_none());

    let handle = wait_for_watcher(
        build_normal_engine(&workspace),
        "crash helper watcher readiness",
    );
    let workspace_id = workspace_id(&workspace);
    let subscriber = crash_subscriber();
    let use_case = handle.workspace_event_use_case();
    if std::env::var_os("TOWER_TEST_STAGE_TRACE_CHILD").is_some() {
        // Reuse the crashed subscriber without resetting its persisted checkpoint.
        let page = crash_page(&*use_case, &workspace_id, &subscriber, None);
        publish_evidence(&control, &handle, &workspace_id, &subscriber, None, page);
        return;
    }
    let stop = std::env::var("TOWER_EVENT_STOP").unwrap();
    assert!(matches!(stop.as_str(), "before_append" | "after_flush"));
    let checkpoint = use_case
        .register_subscriber(&workspace_id, subscriber.clone(), None)
        .unwrap();
    let starting_cursor = checkpoint.delivered_cursor;
    assert_eq!(checkpoint.acknowledged_cursor, starting_cursor);
    if let Some(fanout) = std::env::var_os("TOWER_TEST_FANOUT") {
        handle
            .state
            .write()
            .unwrap()
            .set_plugin_host(Arc::new(FanoutMarker(fanout.into())));
    }
    let baseline = crash_page(&*use_case, &workspace_id, &subscriber, starting_cursor);
    assert!(baseline.events.is_empty());
    assert_eq!(baseline.next_cursor, starting_cursor);

    let mut registry = registry(&handle);
    call(
        &mut registry,
        "tower_create_file",
        json!({"path":"crash.txt","content":"first"}),
    );
    assert_eq!(
        stop, "after_flush",
        "pre-append mutation returned before termination"
    );
    consume_flush_signal(&control);
    call(
        &mut registry,
        "tower_create_file",
        json!({"path":"crash.txt","content":"first"}),
    );
    assert!(
        !control.join("stage").exists(),
        "suppressed overwrite signalled a flush"
    );
    call(
        &mut registry,
        "tower_edit_range",
        json!({"path":"crash.txt","start_byte":0,"end_byte":5,"replacement":"second"}),
    );
    consume_flush_signal(&control);
    call(
        &mut registry,
        "tower_delete_file",
        json!({"path":"crash.txt"}),
    );
    consume_flush_signal(&control);

    let page = crash_page(&*use_case, &workspace_id, &subscriber, starting_cursor);
    assert_mutations(&page.events, starting_cursor);
    publish_evidence(
        &control,
        &handle,
        &workspace_id,
        &subscriber,
        checkpoint.acknowledged_cursor,
        page,
    );
    let observer = ControlObserver::new(&control);
    let deadline = Instant::now() + Duration::from_secs(30);
    let release = control.join("release");
    while !release.exists() {
        observer.wait_for_change(deadline, "crash helper release");
    }
    assert!(std::fs::read(release).unwrap().is_empty());
    teardown_engine(registry, use_case, handle);
}

fn publish_evidence(
    control: &std::path::Path,
    handle: &EngineHandle,
    workspace_id: &WorkspaceId,
    subscriber: &SubscriberId,
    starting_acknowledgement: Option<EventCursor>,
    page: core_engine::domain::ReplayPage,
) {
    let head = page.next_cursor.expect("missing live event head");
    assert!(!page.has_more);
    assert_eq!(head, page.events.last().unwrap().cursor);
    let requested = head.checked_next().unwrap();
    assert_eq!(
        handle
            .workspace_event_use_case()
            .acknowledge(workspace_id, subscriber, requested),
        Err(
            core_engine::ports::WorkspaceEventServiceError::AcknowledgementBeyondDelivered {
                requested,
                delivered: Some(head)
            }
        )
    );
    let evidence = CrashEvidence {
        starting_cursor: page.requested_after,
        head,
        delivered_cursor: head,
        acknowledged_cursor: starting_acknowledgement,
        events: page
            .events
            .into_iter()
            .map(|event| {
                assert_eq!(&event.workspace_id, workspace_id);
                CrashEvent {
                    id: event.id.as_str().to_owned(),
                    cursor: event.cursor,
                    kind: event.kind,
                    path: event.path,
                    version: event.version,
                    timestamp: event.timestamp,
                    origin: event.origin,
                }
            })
            .collect(),
    };
    let temporary = control.join("evidence.tmp");
    std::fs::write(&temporary, serde_json::to_vec(&evidence).unwrap()).unwrap();
    std::fs::rename(temporary, control.join("evidence.json")).unwrap();
}

fn consume_flush_signal(control: &std::path::Path) {
    let stage = control.join("stage");
    assert_eq!(std::fs::read(&stage).unwrap(), b"after_flush");
    std::fs::remove_file(stage).unwrap();
}

struct ControlObserver {
    _watcher: notify::RecommendedWatcher,
    events: mpsc::Receiver<notify::Result<notify::Event>>,
}

impl ControlObserver {
    fn new(control: &std::path::Path) -> Self {
        use notify::Watcher as _;
        let (sender, events) = mpsc::channel();
        let mut watcher = notify::recommended_watcher(move |event| {
            let _ = sender.send(event);
        })
        .unwrap();
        watcher
            .watch(control, notify::RecursiveMode::NonRecursive)
            .unwrap();
        Self {
            _watcher: watcher,
            events,
        }
    }

    fn wait_for_change(&self, deadline: Instant, operation: &str) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "{operation} timed out");
        // A child can exit without writing a file. Bound the wait to recheck liveness.
        let result = self
            .events
            .recv_timeout(remaining.min(Duration::from_millis(100)));
        if !matches!(result, Err(mpsc::RecvTimeoutError::Timeout)) {
            result
                .expect("control watcher disconnected")
                .expect("control directory notification");
        }
    }
}

struct CrashChild(std::process::Child);

impl Drop for CrashChild {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

impl CrashChild {
    fn wait_for_artifact(&mut self, path: &std::path::Path) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(20);
        let observer = ControlObserver::new(path.parent().unwrap());
        loop {
            assert!(
                self.0.try_wait().unwrap().is_none(),
                "crash helper exited early"
            );
            assert!(
                Instant::now() < deadline,
                "crash helper milestone timed out"
            );
            let artifact = std::fs::read(path);
            if !matches!(&artifact, Err(error) if error.kind() == std::io::ErrorKind::NotFound) {
                return artifact.expect("read crash evidence");
            }
            observer.wait_for_change(deadline, "crash helper milestone");
        }
    }

    fn kill_and_reap(mut self) {
        assert!(
            self.0.try_wait().unwrap().is_none(),
            "crash helper exited before termination"
        );
        self.0.kill().expect("terminate live crash helper");
        let status = self.0.wait().expect("reap crash helper");
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt as _;
            assert_eq!(status.signal(), Some(9));
        }
        #[cfg(not(unix))]
        assert!(!status.success());
        assert_eq!(self.0.try_wait().unwrap(), Some(status));
    }
}

fn crash_command(workspace: &std::path::Path, control: &std::path::Path) -> std::process::Command {
    let executable = std::env::current_exe().unwrap();
    let helper_line = format!("{CRASH_HELPER}: test");
    for ignored in [true, false] {
        let mut list = std::process::Command::new(&executable);
        list.arg("--list");
        if ignored {
            list.arg("--ignored");
        }
        let output = list.output().unwrap();
        assert!(output.status.success());
        let listing = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            listing.lines().filter(|line| *line == helper_line).count(),
            1
        );
        if ignored {
            assert_eq!(
                listing
                    .lines()
                    .filter(|line| line.ends_with(": test"))
                    .count(),
                1
            );
        }
    }
    let mut command = std::process::Command::new(executable);
    command
        .args(["--ignored", "--exact", CRASH_HELPER, "--nocapture"])
        .env("TOWER_TEST_WORKSPACE", workspace)
        .env("TOWER_EVENT_CONTROL_DIR", control)
        .env_remove("TOWER_TEST_STAGE_TRACE_CHILD")
        .env_remove("TOWER_TEST_PREPARATION_STAGE_TRACE")
        .env_remove("TOWER_TEST_FANOUT")
        .env_remove("TOWER_EVENT_STOP");
    command
}

fn crash_store(workspace: &std::path::Path) -> SledWorkspaceEventStore {
    let (storage, _, _) = SledStorageAdapter::open(&workspace.join(".tower/db")).unwrap();
    SledWorkspaceEventStore::new(storage.shared_database()).unwrap()
}

#[test]
fn crash_recovery_reconciles_a_durable_unrecorded_change() {
    let workspace = tempdir().unwrap();
    let control = tempdir().unwrap();
    let fanout_dir = tempdir().unwrap();
    let fanout = fanout_dir.path().join("fanout-marker");
    let mut child = CrashChild(
        crash_command(workspace.path(), control.path())
            .env("TOWER_EVENT_STOP", "before_append")
            .env("TOWER_TEST_FANOUT", &fanout)
            .spawn()
            .unwrap(),
    );
    assert_eq!(
        child.wait_for_artifact(&control.path().join("stage")),
        b"before_append"
    );
    assert_eq!(
        std::fs::read(workspace.path().join("crash.txt")).unwrap(),
        b"first"
    );
    assert!(
        !fanout.exists(),
        "live fan-out must wait for durable recording"
    );
    child.kill_and_reap();

    let workspace_id = workspace_id(workspace.path());
    let subscriber = crash_subscriber();
    let version = ContentHash::new(Sha256::digest(b"first").into());
    {
        let store = crash_store(workspace.path());
        assert_eq!(store.head_cursor(&workspace_id).unwrap(), None);
        let checkpoint = store
            .checkpoint(&workspace_id, &subscriber)
            .unwrap()
            .unwrap();
        assert_eq!(checkpoint.delivered_cursor, None);
        assert_eq!(checkpoint.acknowledged_cursor, None);
    }

    let recovery = tempdir().unwrap();
    let trace = recovery.path().join("startup.json");
    let mut restart = CrashChild(
        crash_command(workspace.path(), recovery.path())
            .env("TOWER_TEST_STAGE_TRACE_CHILD", "1")
            .env("TOWER_TEST_PREPARATION_STAGE_TRACE", &trace)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    let observer = ControlObserver::new(recovery.path());
    loop {
        if let Some(status) = restart.0.try_wait().unwrap() {
            assert!(status.success(), "startup repair failed");
            break;
        }
        observer.wait_for_change(deadline, "startup repair");
    }
    let stages: Vec<String> = serde_json::from_slice(&std::fs::read(trace).unwrap()).unwrap();
    assert_eq!(
        stages,
        [
            "storage_open_reload",
            "workspace_event_repair",
            "watcher_registration",
            "watcher_catch_up",
            "watcher_barrier",
            "extension_discovery"
        ]
    );

    let evidence = read_evidence(
        &std::fs::read(recovery.path().join("evidence.json")).unwrap(),
        &workspace_id,
    );
    let repaired = evidence.page(&workspace_id);
    assert_eq!(repaired.requested_after, None);
    assert_eq!(repaired.events.len(), 1);
    let event = &repaired.events[0];
    assert_eq!(event.kind, EventKind::Created);
    assert_eq!(event.origin, EventOrigin::StartupReconciliation);
    assert_eq!(event.path, RelativePath::new("crash.txt"));
    assert_eq!(event.version, Some(version));
    assert_eq!(event.workspace_id, workspace_id);
    assert_eq!(event.cursor, EventCursor::new(1).unwrap());
    assert_eq!(repaired.next_cursor, Some(event.cursor));
    evidence.assert_persisted(workspace.path(), &workspace_id, &subscriber);

    let reopened = build_normal_engine(workspace.path());
    let replayed = crash_page(
        &*reopened.workspace_event_use_case(),
        &workspace_id,
        &subscriber,
        None,
    );
    assert_eq!(
        replayed, repaired,
        "second restart must not duplicate repair"
    );
}

#[test]
fn abrupt_termination_preserves_committed_event_ids_and_cursors() {
    let workspace = tempdir().unwrap();
    let control = tempdir().unwrap();
    let mut child = CrashChild(
        crash_command(workspace.path(), control.path())
            .env("TOWER_EVENT_STOP", "after_flush")
            .spawn()
            .unwrap(),
    );
    let workspace_id = workspace_id(workspace.path());
    let evidence = read_evidence(
        &child.wait_for_artifact(&control.path().join("evidence.json")),
        &workspace_id,
    );
    assert!(!control.path().join("stage").exists());
    let original = evidence.page(&workspace_id);
    assert_mutations(&original.events, evidence.starting_cursor);
    assert_eq!(evidence.head, original.events.last().unwrap().cursor);
    child.kill_and_reap();

    let subscriber = crash_subscriber();
    evidence.assert_persisted(workspace.path(), &workspace_id, &subscriber);

    let reopened = build_normal_engine(workspace.path());
    let use_case = reopened.workspace_event_use_case();
    let page = crash_page(
        &*use_case,
        &workspace_id,
        &subscriber,
        evidence.starting_cursor,
    );
    assert_eq!(page, original);
    let next = crash_page(&*use_case, &workspace_id, &subscriber, page.next_cursor);
    assert!(next.events.is_empty());
    assert_eq!(next.next_cursor, page.next_cursor);
    drop(use_case);
    drop(reopened);
    evidence.assert_persisted(workspace.path(), &workspace_id, &subscriber);
}

#[test]
fn restart_after_retention_does_not_republish_unchanged_files() {
    let workspace = tempdir().unwrap();
    let root = workspace.path();
    configured(root, 2, 32, 3_600);
    let id = workspace_id(root);
    let clock = Arc::new(MutableClock::new(0));
    let open =
        || build_engine_with_event_clock(&opts(root), load(root).unwrap(), clock.clone()).unwrap();
    let subscriber = SubscriberId::new("retention-restart".to_owned()).unwrap();
    let handle = open();
    let use_case = handle.workspace_event_use_case();
    let mut tools = registry(&handle);
    let mut checkpoint = use_case
        .register_subscriber(&id, subscriber.clone(), None)
        .unwrap();
    let files = [("a.txt", "A"), ("b.txt", "B"), ("c.txt", "C")];
    let started = SystemClock::new().now_utc().0;
    for (path, content) in files {
        call(
            &mut tools,
            "tower_create_file",
            json!({"path":path,"content":content}),
        );
    }
    let finished = SystemClock::new().now_utc().0;
    let committed = events(&*use_case, &id, &subscriber);
    assert_eq!(committed.len(), 3);
    for (index, (event, (path, content))) in committed.iter().zip(files).enumerate() {
        let cursor = EventCursor::new(index as u64 + 1).unwrap();
        assert_eq!(event.workspace_id, id);
        assert_eq!(event.cursor, cursor);
        assert_eq!(event.id, EventId::derive(&id, cursor));
        assert_eq!(event.path, RelativePath::new(path));
        assert_eq!(event.kind, EventKind::Created);
        assert_eq!(event.origin, EventOrigin::TowerMutation);
        assert!((started..=finished).contains(&event.timestamp.0));
        assert_eq!(
            event.version,
            Some(ContentHash::new(Sha256::digest(content).into()))
        );
    }
    let [a, b, c] = committed.as_slice() else {
        unreachable!()
    };
    checkpoint.delivered_cursor = Some(c.cursor);
    let report = use_case.run_retention(&id).unwrap();
    assert_eq!(
        report,
        core_engine::ports::RetentionReport {
            retained_events: 2,
            removed_events: 1,
            retained_subscribers: 1,
            removed_subscribers: 0,
            oldest_available_cursor: Some(b.cursor),
            head_cursor: Some(c.cursor),
        }
    );
    let mut total = report.retained_events + report.removed_events;
    assert_eq!(total, 3);
    teardown_engine(tools, use_case, handle);

    let store = crash_store(root);
    assert_eq!(
        store.latest_path_state(&id, &a.path).unwrap(),
        Some(LatestPathState {
            kind: a.kind,
            version: a.version,
            cursor: a.cursor,
        })
    );
    assert_eq!(store.checkpoints(&id).unwrap(), [checkpoint.clone()]);
    let before = store.snapshot_event_tree().unwrap();
    drop(store);

    let reopened = open();
    let use_case = reopened.workspace_event_use_case();
    assert_eq!(
        use_case
            .replay(&id, &subscriber, Some(a.cursor), 100)
            .unwrap(),
        ReplayOutcome::Gap(HistoryGap {
            kind: HistoryGapKind::HistoryPruned,
            requested_after: Some(a.cursor),
            oldest_available: Some(b.cursor),
            recovery_cursor: Some(b.cursor),
        })
    );
    teardown_engine(registry(&reopened), use_case, reopened);
    assert_eq!(crash_store(root).snapshot_event_tree().unwrap(), before);

    let reopened = open();
    let use_case = reopened.workspace_event_use_case();
    let retained = require_page(
        use_case
            .replay_from_recovery(&id, &subscriber, Some(b.cursor), 100)
            .unwrap(),
    );
    assert_complete_events(&committed[1..], &retained.events);
    assert_eq!(retained.next_cursor, Some(c.cursor));
    assert!(!retained.has_more);
    let tools = registry(&reopened);
    teardown_engine(tools, use_case, reopened);
    assert_eq!(crash_store(root).snapshot_event_tree().unwrap(), before);

    let reopened = open();
    let use_case = reopened.workspace_event_use_case();
    let mut tools = registry(&reopened);
    clock.set(1);
    let started = SystemClock::new().now_utc().0;
    call(
        &mut tools,
        "tower_create_file",
        json!({"path":"a.txt","content":"A2"}),
    );
    let (next, cursor) = replay_page(&*use_case, &id, &subscriber, Some(c.cursor));
    let updated = c.cursor.checked_next().unwrap();
    assert_eq!(cursor, Some(updated));
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].workspace_id, id);
    assert_eq!(next[0].cursor, updated);
    assert_eq!(next[0].id, EventId::derive(&id, updated));
    assert_eq!(next[0].kind, EventKind::Updated);
    assert_eq!(next[0].origin, EventOrigin::TowerMutation);
    let finished = SystemClock::new().now_utc().0;
    assert!((started..=finished).contains(&next[0].timestamp.0));
    assert_eq!(next[0].path, a.path);
    assert_eq!(
        next[0].version,
        Some(ContentHash::new(Sha256::digest(b"A2").into()))
    );
    checkpoint.delivered_cursor = Some(updated);
    checkpoint.last_activity = Timestamp(1);
    let report = use_case.run_retention(&id).unwrap();
    assert_eq!(report.retained_events, 2);
    assert_eq!(report.retained_subscribers, 1);
    assert_eq!(report.removed_subscribers, 0);
    assert_eq!(report.removed_events, 1);
    assert_eq!(report.head_cursor, Some(updated));
    assert_eq!(report.oldest_available_cursor, Some(c.cursor));
    total += report.removed_events;
    assert_eq!(total, 4);
    teardown_engine(tools, use_case, reopened);
    let store = crash_store(root);
    assert_eq!(store.checkpoints(&id).unwrap(), [checkpoint]);
    assert_eq!(store.head_cursor(&id).unwrap(), Some(updated));
    assert_eq!(store.oldest_available_cursor(&id).unwrap(), Some(c.cursor));
    assert_complete_events(
        &[c.clone(), next[0].clone()],
        &store
            .replay_events(&id, None, std::num::NonZeroUsize::new(100).unwrap())
            .unwrap(),
    );
}

fn assert_created_events(
    committed: &[WorkspaceEvent],
    id: &WorkspaceId,
    started: u64,
    finished: u64,
) {
    for event in committed {
        assert_eq!(&event.workspace_id, id);
        assert_eq!(event.id, EventId::derive(id, event.cursor));
        assert_eq!(event.kind, EventKind::Created);
        assert_eq!(event.origin, EventOrigin::TowerMutation);
        assert!((started..=finished).contains(&event.timestamp.0));
        assert_eq!(
            event.version,
            Some(ContentHash::new(Sha256::digest(event.path.as_str()).into()))
        );
    }
}

fn initial_retention(
    use_case: &dyn WorkspaceEventUseCase,
    id: &WorkspaceId,
    two: EventCursor,
    three: EventCursor,
) -> core_engine::ports::RetentionReport {
    let report = use_case.run_retention(id).unwrap();
    assert_eq!(
        report,
        core_engine::ports::RetentionReport {
            retained_events: 2,
            removed_events: 1,
            retained_subscribers: 1,
            removed_subscribers: 0,
            oldest_available_cursor: Some(two),
            head_cursor: Some(three),
        }
    );
    report
}

#[test]
fn expired_history_reports_a_gap_and_recovery_cursor() {
    let workspace = tempdir().unwrap();
    let root = workspace.path();
    configured(root, 2, 32, 3_600);
    let id = workspace_id(root);
    let clock = Arc::new(MutableClock::new(0));
    let open =
        || build_engine_with_event_clock(&opts(root), load(root).unwrap(), clock.clone()).unwrap();
    let subscriber = SubscriberId::new("history-gap".to_owned()).unwrap();
    let one = EventCursor::new(1).unwrap();
    let two = EventCursor::new(2).unwrap();
    let three = EventCursor::new(3).unwrap();
    let handle = open();
    let use_case = handle.workspace_event_use_case();
    let mut tools = registry(&handle);
    let mut checkpoint = use_case
        .register_subscriber(&id, subscriber.clone(), None)
        .unwrap();
    let started = SystemClock::new().now_utc().0;
    for name in ["one.txt", "two.txt", "three.txt"] {
        call(
            &mut tools,
            "tower_create_file",
            json!({"path":name,"content":name}),
        );
    }
    let finished = SystemClock::new().now_utc().0;
    let committed = events(&*use_case, &id, &subscriber);
    assert_eq!(
        committed
            .iter()
            .map(|event| (event.cursor, event.path.as_str()))
            .collect::<Vec<_>>(),
        [(one, "one.txt"), (two, "two.txt"), (three, "three.txt")]
    );
    assert_created_events(&committed, &id, started, finished);
    checkpoint.delivered_cursor = Some(three);
    checkpoint.acknowledged_cursor = Some(one);
    assert_eq!(
        use_case.acknowledge(&id, &subscriber, one).unwrap(),
        checkpoint
    );
    let report = initial_retention(&*use_case, &id, two, three);
    assert_eq!(report.retained_events + report.removed_events, 3);
    let check_gaps = |handle: &EngineHandle,
                      expected: &core_engine::domain::SubscriberCheckpoint| {
        let use_case = handle.workspace_event_use_case();
        let check = || {
            assert_eq!(
                &use_case.acknowledge(&id, &subscriber, one).unwrap(),
                expected
            )
        };
        check();
        for requested_after in [Some(one), None] {
            let gap = ReplayOutcome::Gap(HistoryGap {
                kind: HistoryGapKind::HistoryPruned,
                requested_after,
                oldest_available: Some(two),
                recovery_cursor: Some(two),
            });
            assert_eq!(
                use_case
                    .replay(&id, &subscriber, requested_after, 100)
                    .unwrap(),
                gap
            );
            check();
            assert_eq!(
                use_case
                    .replay_from_recovery(&id, &subscriber, requested_after, 1)
                    .unwrap(),
                gap
            );
            check();
        }
    };
    let recover = |use_case: &dyn WorkspaceEventUseCase| {
        for (limit, expected, next, has_more) in [
            (100, &committed[1..], three, false),
            (1, &committed[1..2], two, true),
        ] {
            let page = require_page(
                use_case
                    .replay_from_recovery(&id, &subscriber, Some(two), limit)
                    .unwrap(),
            );
            assert_complete_events(expected, &page.events);
            assert_eq!(page.requested_after, Some(two));
            assert_eq!(page.next_cursor, Some(next));
            assert_eq!(page.has_more, has_more);
        }
        let page = require_page(use_case.replay(&id, &subscriber, Some(two), 1).unwrap());
        assert_complete_events(&committed[2..], &page.events);
        assert_eq!(page.requested_after, Some(two));
        assert_eq!(page.next_cursor, Some(three));
        assert!(!page.has_more);
    };
    clock.set(1);
    check_gaps(&handle, &checkpoint);
    recover(&*use_case);
    checkpoint.last_activity = Timestamp(1);
    assert_eq!(
        use_case.acknowledge(&id, &subscriber, one).unwrap(),
        checkpoint
    );
    teardown_engine(tools, use_case, handle);

    let store = crash_store(root);
    assert_eq!(store.head_cursor(&id).unwrap(), Some(three));
    assert_eq!(store.oldest_available_cursor(&id).unwrap(), Some(two));
    assert_eq!(store.checkpoints(&id).unwrap(), [checkpoint.clone()]);
    assert_complete_events(
        &committed[1..],
        &store
            .replay_events(&id, None, std::num::NonZeroUsize::new(100).unwrap())
            .unwrap(),
    );
    let before = store.snapshot_event_tree().unwrap();
    drop(store);

    clock.set(2);
    let reopened = open();
    check_gaps(&reopened, &checkpoint);
    drop(reopened);
    assert_eq!(crash_store(root).snapshot_event_tree().unwrap(), before);

    let reopened = open();
    let use_case = reopened.workspace_event_use_case();
    check_gaps(&reopened, &checkpoint);
    recover(&*use_case);
    checkpoint.last_activity = Timestamp(2);
    assert_eq!(
        use_case.acknowledge(&id, &subscriber, one).unwrap(),
        checkpoint
    );
}

#[test]
fn expired_and_capacity_evicted_subscribers_receive_recovery_gaps() {
    let workspace = tempdir().unwrap();
    let root = workspace.path();
    configured(root, 2, 2, 5);
    let id = workspace_id(root);
    let clock = Arc::new(MutableClock::new(0));
    let open =
        || build_engine_with_event_clock(&opts(root), load(root).unwrap(), clock.clone()).unwrap();
    let handle = open();
    let use_case = handle.workspace_event_use_case();
    let mut tools = registry(&handle);
    let subscriber = |name: &str| SubscriberId::new(name.to_owned()).unwrap();
    let expired = subscriber("expired");
    let active = subscriber("active");
    let victim = subscriber("victim");
    let newcomer = subscriber("newcomer");
    let one = EventCursor::new(1).unwrap();
    let two = EventCursor::new(2).unwrap();
    let three = EventCursor::new(3).unwrap();
    let four = EventCursor::new(4).unwrap();

    let expired_state = use_case
        .register_subscriber(&id, expired.clone(), None)
        .unwrap();
    let started = SystemClock::new().now_utc().0;
    for path in ["a.txt", "b.txt", "c.txt"] {
        call(
            &mut tools,
            "tower_create_file",
            json!({"path":path,"content":path}),
        );
    }
    let finished = SystemClock::new().now_utc().0;
    let committed = events(&*use_case, &id, &expired);
    assert_eq!(
        committed
            .iter()
            .map(|event| (event.cursor, event.path.as_str()))
            .collect::<Vec<_>>(),
        [(one, "a.txt"), (two, "b.txt"), (three, "c.txt")]
    );
    assert_eq!(expired_state.last_activity, Timestamp(0));
    assert_created_events(&committed, &id, started, finished);
    let report = initial_retention(&*use_case, &id, two, three);
    let mut total = 2 + report.removed_events;
    assert_eq!(total, 3);
    teardown_engine(tools, use_case, handle);
    let before_initial_gap = crash_store(root).snapshot_event_tree().unwrap();
    let handle = open();
    let use_case = handle.workspace_event_use_case();
    assert_eq!(
        use_case.replay(&id, &expired, Some(one), 2).unwrap(),
        ReplayOutcome::Gap(HistoryGap {
            kind: HistoryGapKind::HistoryPruned,
            requested_after: Some(one),
            oldest_available: Some(two),
            recovery_cursor: Some(two),
        })
    );
    drop(use_case);
    drop(handle);
    assert_eq!(
        crash_store(root).snapshot_event_tree().unwrap(),
        before_initial_gap
    );
    let handle = open();
    let use_case = handle.workspace_event_use_case();
    let mut tools = registry(&handle);
    let register = |name: &SubscriberId, time| {
        let checkpoint = use_case
            .register_subscriber(&id, name.clone(), Some(three))
            .unwrap();
        assert_eq!(
            checkpoint,
            core_engine::domain::SubscriberCheckpoint {
                workspace_id: id.clone(),
                subscriber_id: name.clone(),
                delivered_cursor: Some(three),
                acknowledged_cursor: Some(three),
                last_activity: Timestamp(time),
            }
        );
        checkpoint
    };
    let check = |handle: &EngineHandle,
                 name: &SubscriberId,
                 head,
                 expected: Option<core_engine::domain::SubscriberCheckpoint>| {
        let service = handle.workspace_event_use_case();
        if let Some(expected) = expected {
            assert_eq!(
                service
                    .acknowledge(&id, name, expected.acknowledged_cursor.unwrap())
                    .unwrap(),
                expected
            );
        } else {
            assert!(matches!(
                service.replay(&id, name, Some(head), 1).unwrap(),
                ReplayOutcome::Gap(HistoryGap {
                    kind: HistoryGapKind::SubscriberStateMissing,
                    ..
                })
            ));
        }
    };
    let retention = |oldest, head, removed_events, retained_subscribers, removed_subscribers| {
        let report = use_case.run_retention(&id).unwrap();
        assert_eq!(
            report,
            core_engine::ports::RetentionReport {
                retained_events: 2,
                removed_events,
                retained_subscribers,
                removed_subscribers,
                oldest_available_cursor: Some(oldest),
                head_cursor: Some(head),
            }
        );
        report.removed_events
    };

    let page = require_page(
        use_case
            .replay_from_recovery(&id, &expired, Some(two), 2)
            .unwrap(),
    );
    assert_complete_events(&committed[1..], &page.events);
    assert_eq!(page.next_cursor, Some(three));
    assert!(!page.has_more);
    let page = require_page(use_case.replay(&id, &expired, Some(two), 1).unwrap());
    assert_complete_events(&committed[2..], &page.events);
    let expired_state = register(&expired, 0);

    clock.set(4);
    let mut active_state = register(&active, 4);
    retention(two, three, 0, 2, 0);
    check(&handle, &expired, three, Some(expired_state.clone()));
    check(&handle, &active, three, Some(active_state.clone()));

    clock.set(6);
    let victim_state = register(&victim, 6);
    check(&handle, &expired, three, None);
    check(&handle, &active, three, Some(active_state.clone()));
    check(&handle, &victim, three, Some(victim_state.clone()));
    let page = require_page(
        use_case
            .replay(&id, &victim, victim_state.acknowledged_cursor, 1)
            .unwrap(),
    );
    assert!(page.events.is_empty());
    assert_eq!(page.next_cursor, Some(three));
    assert!(!page.has_more);
    check(&handle, &victim, three, Some(victim_state.clone()));
    retention(two, three, 0, 2, 0);

    clock.set(7);
    let started = SystemClock::new().now_utc().0;
    call(
        &mut tools,
        "tower_create_file",
        json!({"path":"d.txt","content":"d.txt"}),
    );
    total += retention(three, four, 1, 2, 0);
    assert_eq!(total, 4);
    let page = require_page(
        use_case
            .replay(&id, &active, active_state.acknowledged_cursor, 1)
            .unwrap(),
    );
    assert_eq!(page.next_cursor, Some(four));
    assert!(!page.has_more);
    assert_eq!(page.events.len(), 1);
    let last = &page.events[0];
    assert_eq!(last.workspace_id, id);
    assert_eq!(last.cursor, four);
    assert_eq!(last.id, EventId::derive(&id, four));
    assert_eq!(last.path, RelativePath::new("d.txt"));
    assert_eq!(last.kind, EventKind::Created);
    assert_eq!(last.origin, EventOrigin::TowerMutation);
    let finished = SystemClock::new().now_utc().0;
    assert!((started..=finished).contains(&last.timestamp.0));
    assert_eq!(
        last.version,
        Some(ContentHash::new(Sha256::digest(b"d.txt").into()))
    );
    active_state.delivered_cursor = Some(four);
    active_state.last_activity = Timestamp(7);
    check(&handle, &active, four, Some(active_state.clone()));
    active_state.acknowledged_cursor = Some(four);
    assert_eq!(
        use_case.acknowledge(&id, &active, four).unwrap(),
        active_state
    );
    check(&handle, &victim, four, Some(victim_state.clone()));

    clock.set(8);
    let mut newcomer_state = register(&newcomer, 8);
    check(&handle, &active, four, Some(active_state.clone()));
    check(&handle, &newcomer, four, Some(newcomer_state.clone()));
    let expected = [committed[2].clone(), last.clone()];
    let verify = |handle: &EngineHandle,
                  newcomer_state: &core_engine::domain::SubscriberCheckpoint| {
        let use_case = handle.workspace_event_use_case();
        for removed in [&expired_state, &victim_state] {
            let requested_after = removed.acknowledged_cursor;
            assert_eq!(
                use_case
                    .replay(&id, &removed.subscriber_id, requested_after, 1)
                    .unwrap(),
                ReplayOutcome::Gap(HistoryGap {
                    kind: HistoryGapKind::SubscriberStateMissing,
                    requested_after,
                    oldest_available: Some(three),
                    recovery_cursor: Some(three),
                })
            );
            check(handle, &removed.subscriber_id, four, None);
            check(handle, &active, four, Some(active_state.clone()));
            check(handle, &newcomer, four, Some(newcomer_state.clone()));
        }
        let page = require_page(
            use_case
                .replay(&id, &active, active_state.acknowledged_cursor, 1)
                .unwrap(),
        );
        assert!(page.events.is_empty());
        assert_eq!(page.next_cursor, Some(four));
        assert!(!page.has_more);
        check(handle, &active, four, Some(active_state.clone()));
    };
    let replay_newcomer = |use_case: &dyn WorkspaceEventUseCase| {
        let page = require_page(
            use_case
                .replay_from_recovery(&id, &newcomer, Some(three), 2)
                .unwrap(),
        );
        assert_complete_events(&expected, &page.events);
        assert_eq!(page.next_cursor, Some(four));
        assert!(!page.has_more);
    };
    verify(&handle, &newcomer_state);
    retention(three, four, 0, 2, 0);
    replay_newcomer(&*use_case);
    newcomer_state.delivered_cursor = Some(four);
    check(&handle, &newcomer, four, Some(newcomer_state.clone()));
    check(&handle, &active, four, Some(active_state.clone()));
    teardown_engine(tools, use_case, handle);
    let before_gaps = crash_store(root).snapshot_event_tree().unwrap();

    let handle = open();
    verify(&handle, &newcomer_state);
    drop(handle);
    assert_eq!(
        crash_store(root).snapshot_event_tree().unwrap(),
        before_gaps
    );

    let handle = open();
    let use_case = handle.workspace_event_use_case();
    verify(&handle, &newcomer_state);
    replay_newcomer(&*use_case);
    newcomer_state.delivered_cursor = Some(four);
    check(&handle, &newcomer, four, Some(newcomer_state.clone()));
    check(&handle, &active, four, Some(active_state.clone()));
    teardown_engine(registry(&handle), use_case, handle);

    let store = crash_store(root);
    assert_eq!(store.head_cursor(&id).unwrap(), Some(four));
    assert_eq!(store.oldest_available_cursor(&id).unwrap(), Some(three));
    assert_eq!(
        store.checkpoints(&id).unwrap(),
        [active_state.clone(), newcomer_state.clone()]
    );
    assert_complete_events(
        &expected,
        &store
            .replay_events(&id, None, std::num::NonZeroUsize::new(100).unwrap())
            .unwrap(),
    );
    let before = store.snapshot_event_tree().unwrap();
    drop(store);

    let reopened = open();
    verify(&reopened, &newcomer_state);
    replay_newcomer(&*reopened.workspace_event_use_case());
    check(&reopened, &active, four, Some(active_state.clone()));
    check(&reopened, &newcomer, four, Some(newcomer_state));
    drop(reopened);
    assert_eq!(crash_store(root).snapshot_event_tree().unwrap(), before);

    let tie_workspace = tempdir().unwrap();
    let root = tie_workspace.path();
    configured(root, 2, 2, 5);
    let id = workspace_id(root);
    let clock = Arc::new(MutableClock::new(0));
    let open =
        || build_engine_with_event_clock(&opts(root), load(root).unwrap(), clock.clone()).unwrap();
    let tied = open();
    let use_case = tied.workspace_event_use_case();
    let b = subscriber("b");
    let a = subscriber("a");
    let c = subscriber("c");
    let b_state = use_case.register_subscriber(&id, b.clone(), None).unwrap();
    let a_state = use_case.register_subscriber(&id, a.clone(), None).unwrap();
    assert_eq!(b_state.last_activity, Timestamp(0));
    assert_eq!(a_state.last_activity, Timestamp(0));
    clock.set(1);
    let c_state = use_case.register_subscriber(&id, c.clone(), None).unwrap();
    assert_eq!(c_state.last_activity, Timestamp(1));
    let verify_tie = |handle: &EngineHandle| {
        let use_case = handle.workspace_event_use_case();
        assert_eq!(
            use_case.replay(&id, &a, None, 1).unwrap(),
            ReplayOutcome::Gap(HistoryGap {
                kind: HistoryGapKind::SubscriberStateMissing,
                requested_after: None,
                oldest_available: None,
                recovery_cursor: None,
            })
        );
        for state in [&b_state, &c_state] {
            assert_eq!(state.workspace_id, id);
            assert_eq!(state.acknowledged_cursor, None);
            assert_eq!(state.delivered_cursor, None);
            let page = require_page(use_case.replay(&id, &state.subscriber_id, None, 1).unwrap());
            assert!(page.events.is_empty());
            assert_eq!(page.next_cursor, None);
            assert!(!page.has_more);
        }
    };
    verify_tie(&tied);
    assert_eq!(
        use_case.run_retention(&id).unwrap(),
        core_engine::ports::RetentionReport {
            retained_events: 0,
            removed_events: 0,
            retained_subscribers: 2,
            removed_subscribers: 0,
            oldest_available_cursor: None,
            head_cursor: None,
        }
    );
    teardown_engine(registry(&tied), use_case, tied);
    let store = crash_store(root);
    assert_eq!(
        store.checkpoints(&id).unwrap(),
        [b_state.clone(), c_state.clone()]
    );
    assert_eq!(store.head_cursor(&id).unwrap(), None);
    assert_eq!(store.oldest_available_cursor(&id).unwrap(), None);
    let before = store.snapshot_event_tree().unwrap();
    drop(store);

    let reopened = open();
    verify_tie(&reopened);
    drop(reopened);
    assert_eq!(crash_store(root).snapshot_event_tree().unwrap(), before);

    // LRU alone would remove just one of these two expired subscribers.
    clock.set(7);
    let reopened = open();
    let only = reopened
        .workspace_event_use_case()
        .register_subscriber(&id, a, None)
        .unwrap();
    drop(reopened);
    assert_eq!(crash_store(root).checkpoints(&id).unwrap(), [only]);
}

#[test]
fn daemon_wiring_isolates_workspace_event_history() {
    let roots = [tempdir().unwrap(), tempdir().unwrap()];
    assert_ne!(
        roots[0].path().canonicalize().unwrap(),
        roots[1].path().canonicalize().unwrap()
    );
    let ids = roots.each_ref().map(|root| workspace_id(root.path()));
    assert_ne!(ids[0], ids[1]);
    let shared = SubscriberId::new("shared-name".to_owned()).unwrap();
    let names = ["left-only", "right-only"];
    let local = names.map(|name| SubscriberId::new(name.to_owned()).unwrap());
    let open = || {
        roots
            .each_ref()
            .map(|root| build_normal_engine(root.path()))
    };
    for root in &roots {
        configured(root.path(), 2, 32, 3_600);
    }

    let handles = open();
    let mut histories = Vec::new();
    let mut checkpoints = Vec::new();
    for (side, handle) in handles.iter().enumerate() {
        let id = &ids[side];
        let service = handle.workspace_event_use_case();
        service
            .register_subscriber(id, shared.clone(), None)
            .unwrap();
        let mut tools = registry(handle);
        let mut paths = Vec::new();
        for number in 1..=3 + side {
            let path = format!("{}-{number}.txt", names[side]);
            call(
                &mut tools,
                "tower_create_file",
                json!({"path":path,"content":path}),
            );
            paths.push(path);
        }
        let history = events(&*service, id, &shared);
        assert_eq!(history.len(), paths.len());
        for (index, (event, path)) in history.iter().zip(paths).enumerate() {
            let cursor = EventCursor::new(index as u64 + 1).unwrap();
            assert_eq!(event.workspace_id, *id);
            assert_eq!(event.cursor, cursor);
            assert_eq!(event.id, EventId::derive(id, cursor));
            assert_eq!(event.path, RelativePath::new(&path));
            assert_eq!(
                event.version,
                Some(ContentHash::new(Sha256::digest(path.as_bytes()).into()))
            );
        }
        let head = history.last().unwrap().cursor;
        let acknowledged = history[side].cursor;
        let checkpoint = service.acknowledge(id, &shared, acknowledged).unwrap();
        assert_eq!(checkpoint.acknowledged_cursor, Some(acknowledged));
        assert_eq!(checkpoint.delivered_cursor, Some(head));
        let private = service
            .register_subscriber(id, local[side].clone(), Some(head))
            .unwrap();
        let report = service.run_retention(id).unwrap();
        assert_eq!(report.removed_events, (history.len() - 2) as u64);
        assert_eq!(
            report.oldest_available_cursor,
            Some(history[history.len() - 2].cursor)
        );
        assert_eq!(report.head_cursor, Some(head));
        histories.push(history);
        checkpoints.push([checkpoint, private]);
    }
    assert_ne!(histories[0][0].id, histories[1][0].id);

    for handles in std::iter::once(handles).chain(std::iter::once_with(open)) {
        for (side, handle) in handles.iter().enumerate() {
            let id = &ids[side];
            let foreign = 1 - side;
            let service = handle.workspace_event_use_case();
            let history = &histories[side];
            let suffix = &history[history.len() - 2..];
            let oldest = Some(suffix[0].cursor);
            let head = Some(suffix[1].cursor);
            for checkpoint in &checkpoints[side] {
                assert_eq!(
                    &service
                        .acknowledge(
                            id,
                            &checkpoint.subscriber_id,
                            checkpoint.acknowledged_cursor.unwrap()
                        )
                        .unwrap(),
                    checkpoint
                );
            }
            let gap = |kind| {
                ReplayOutcome::Gap(HistoryGap {
                    kind,
                    requested_after: None,
                    oldest_available: oldest,
                    recovery_cursor: oldest,
                })
            };
            assert_eq!(
                service.replay(id, &local[foreign], None, 10).unwrap(),
                gap(HistoryGapKind::SubscriberStateMissing)
            );
            assert_eq!(
                service.replay(id, &shared, None, 10).unwrap(),
                gap(HistoryGapKind::HistoryPruned)
            );
            assert_eq!(
                service.replay(&ids[foreign], &shared, None, 10).unwrap(),
                ReplayOutcome::Gap(HistoryGap {
                    kind: HistoryGapKind::SubscriberStateMissing,
                    requested_after: None,
                    oldest_available: None,
                    recovery_cursor: None,
                })
            );
            let page = require_page(
                service
                    .replay_from_recovery(id, &shared, oldest, 10)
                    .unwrap(),
            );
            assert_complete_events(suffix, &page.events);
            assert_eq!(page.next_cursor, head);
            assert!(!page.has_more);
            let current = service
                .acknowledge(
                    id,
                    &shared,
                    checkpoints[side][0].acknowledged_cursor.unwrap(),
                )
                .unwrap();
            checkpoints[side][0].last_activity = current.last_activity;
            assert_eq!(current, checkpoints[side][0]);
        }
        drop(handles);
        for (side, root) in roots.iter().enumerate() {
            let store = crash_store(root.path());
            let id = &ids[side];
            let history = &histories[side];
            let suffix = &history[history.len() - 2..];
            assert_eq!(store.head_cursor(id).unwrap(), Some(suffix[1].cursor));
            assert_eq!(
                store.oldest_available_cursor(id).unwrap(),
                Some(suffix[0].cursor)
            );
            assert_complete_events(
                suffix,
                &store
                    .replay_events(id, None, std::num::NonZeroUsize::new(10).unwrap())
                    .unwrap(),
            );
            let actual = store.checkpoints(id).unwrap();
            assert_eq!(actual.len(), 2);
            for checkpoint in &checkpoints[side] {
                assert!(actual.contains(checkpoint));
            }
            for event in history {
                assert_eq!(
                    store.latest_path_state(id, &event.path).unwrap(),
                    Some(LatestPathState {
                        kind: event.kind,
                        version: event.version,
                        cursor: event.cursor,
                    })
                );
            }
            let foreign = &ids[1 - side];
            assert_eq!(store.head_cursor(foreign).unwrap(), None);
            assert_eq!(store.oldest_available_cursor(foreign).unwrap(), None);
            assert!(store.checkpoints(foreign).unwrap().is_empty());
            assert!(
                store
                    .replay_events(foreign, None, std::num::NonZeroUsize::new(10).unwrap())
                    .unwrap()
                    .is_empty()
            );
            for event in &histories[1 - side] {
                assert_eq!(store.latest_path_state(id, &event.path).unwrap(), None);
                assert_eq!(store.latest_path_state(foreign, &event.path).unwrap(), None);
            }
            assert_eq!(store.snapshot_event_tree().unwrap().len(), 1);
        }
    }
}

struct ReplayWorkers {
    stop: Arc<AtomicBool>,
    handles: Vec<thread::JoinHandle<Result<(), &'static str>>>,
}

impl ReplayWorkers {
    fn stop_and_join(&mut self) -> Result<(), &'static str> {
        self.stop.store(true, Ordering::Release);
        for worker in &self.handles {
            worker.thread().unpark();
        }
        let mut result = Ok(());
        for worker in self.handles.drain(..) {
            match worker.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => result = Err(error),
                Err(_) => result = Err("replay worker panicked"),
            }
        }
        result
    }
}

impl Drop for ReplayWorkers {
    fn drop(&mut self) {
        let _ = self.stop_and_join();
    }
}

#[test]
fn slow_subscribers_do_not_stall_workspace_indexing() -> Result<(), &'static str> {
    const READERS: usize = 100;
    let workspace = tempdir().unwrap();
    let id = workspace_id(workspace.path());
    let mut options = opts(workspace.path());
    options.extensions_dir = Some(workspace.path().join(".tower/extensions-empty"));
    // Keep subscriber activity in one logical second across the replay schedule.
    // The visibility deadline still measures real elapsed time.
    let clock = Arc::new(MutableClock::new(SystemClock::new().now_utc().0));
    let handle = wait_for_watcher(
        build_engine_with_event_clock(&options, TowerConfig::default(), clock).unwrap(),
        "contention watcher readiness",
    );
    let service = handle.workspace_event_use_case();
    let mut tools = registry(&handle);
    call(
        &mut tools,
        "tower_create_file",
        json!({"path":"backlog.txt","content":"backlog"}),
    );
    let observer = SubscriberId::new("contention-observer".to_owned()).unwrap();
    service
        .register_subscriber(&id, observer.clone(), None)
        .unwrap();
    let head = replay_page(&*service, &id, &observer, None)
        .1
        .expect("retained backlog head");
    service.acknowledge(&id, &observer, head).unwrap();
    let subscribers: Vec<_> = (0..READERS)
        .map(|worker| {
            let subscriber = SubscriberId::new(format!("slow-{worker:03}")).unwrap();
            service
                .register_subscriber(&id, subscriber.clone(), None)
                .unwrap();
            let (backlog, cursor) = replay_page(&*service, &id, &subscriber, None);
            assert_eq!(backlog.len(), 1);
            assert_eq!(cursor, Some(head));
            subscriber
        })
        .collect();
    let mut workers = ReplayWorkers {
        stop: Arc::new(AtomicBool::new(false)),
        handles: Vec::with_capacity(READERS),
    };
    let (ready_tx, ready_rx) = mpsc::channel();
    let (release, barrier) = crossbeam_channel::bounded::<()>(0);
    let readiness_deadline = Instant::now() + Duration::from_secs(10);
    for (worker, subscriber) in subscribers.into_iter().enumerate() {
        let service = Arc::clone(&service);
        let id = id.clone();
        let stop = Arc::clone(&workers.stop);
        let ready = ready_tx.clone();
        let barrier = barrier.clone();
        workers.handles.push(thread::spawn(move || {
            ready.send(worker).map_err(|_| "replay worker arrival")?;
            // Disconnecting the shared channel releases every waiter, including on partial startup.
            if barrier.recv_deadline(readiness_deadline)
                != Err(crossbeam_channel::RecvTimeoutError::Disconnected)
            {
                return Err("replay worker barrier");
            }
            let mut readiness = Some(ready);
            while !stop.load(Ordering::Acquire) {
                let page = match service.replay(&id, &subscriber, None, 1) {
                    Ok(ReplayOutcome::Page(page)) => page,
                    Ok(ReplayOutcome::Gap(_)) => return Err("replay worker gap"),
                    Err(core_engine::ports::WorkspaceEventServiceError::Store(
                        core_engine::ports::WorkspaceEventStoreError::Conflict,
                    )) => return Err("replay worker checkpoint conflict"),
                    Err(_) => return Err("replay worker replay failed"),
                };
                if page.events.len() != 1 || page.events[0].cursor != head {
                    return Err("replay worker backlog");
                }
                if let Some(ready) = readiness.take() {
                    ready.send(worker).map_err(|_| "replay worker readiness")?;
                }
                thread::park_timeout(Duration::from_millis(50));
            }
            Ok(())
        }));
    }
    drop(ready_tx);
    let wait_for_workers = |operation: &'static str| {
        let mut seen = HashSet::new();
        for _ in 0..READERS {
            let worker = ready_rx
                .recv_timeout(readiness_deadline.saturating_duration_since(Instant::now()))
                .map_err(|_| operation)?;
            if !seen.insert(worker) {
                return Err(operation);
            }
        }
        (Instant::now() < readiness_deadline)
            .then_some(())
            .ok_or(operation)
    };
    let arrival = wait_for_workers("replay worker arrival");
    drop(release);
    let visibility = (|| {
        arrival?;
        wait_for_workers("replay worker readiness")?;
        if workers.handles.iter().any(|worker| worker.is_finished()) {
            return Err("replay worker exited early");
        }
        let path = "contended.txt";
        let content = b"contention";
        let file = workspace.path().join(path);
        let deadline = Instant::now() + Duration::from_secs(1);
        std::fs::write(file, content).map_err(|_| "contention filesystem write")?;
        let mut indexed = false;
        let mut observed = false;
        while Instant::now() < deadline && !(indexed && observed) {
            if workers.handles.iter().any(|worker| worker.is_finished()) {
                return Err("replay worker exited early");
            }
            if !indexed {
                let state = handle.state.read().unwrap();
                let workspace = state.workspace.read().unwrap();
                let index = state.index.read().unwrap();
                let paths = FileSearch::new(&index, &workspace)
                    .find_file(path)
                    .map_err(|_| "contention index lookup")?;
                indexed = paths.contains(&RelativePath::new(path));
            }
            if !observed {
                let ReplayOutcome::Page(page) = service
                    .replay(&id, &observer, Some(head), 1)
                    .map_err(|_| "contention observer replay")?
                else {
                    return Err("contention observer gap");
                };
                if let Some(event) = page.events.first() {
                    assert_eq!(event.path, RelativePath::new(path));
                    assert_eq!(event.kind, EventKind::Created);
                    assert_eq!(event.origin, EventOrigin::ExternalWatcher);
                    assert_eq!(
                        event.version,
                        Some(ContentHash::new(Sha256::digest(content).into()))
                    );
                    assert_eq!(event.cursor, head.checked_next().unwrap());
                    assert_eq!(event.id, EventId::derive(&id, event.cursor));
                    assert_eq!(page.next_cursor, Some(event.cursor));
                    assert!(!page.has_more);
                    observed = true;
                }
            }
            if !(indexed && observed) {
                thread::sleep(
                    Duration::from_millis(10)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
        }
        if !observed {
            return Err("contention replay visibility");
        }
        if !indexed {
            return Err("contention index visibility");
        }
        if Instant::now() > deadline {
            return Err("contention visibility deadline");
        }
        Ok(())
    })();
    let joined = workers.stop_and_join();
    teardown_engine(tools, service, handle);
    joined.and(visibility)
}

struct FailBeforeRename {
    delegate: Box<dyn FileSystemPort + Send + Sync>,
    target: RelativePath,
    hit: Arc<AtomicBool>,
}

impl FileSystemPort for FailBeforeRename {
    fn read(&self, path: &RelativePath) -> Result<Vec<u8>, PortError> {
        self.delegate.read(path)
    }

    fn write(&mut self, path: RelativePath, bytes: Vec<u8>) -> Result<(), PortError> {
        self.delegate.write(path, bytes)
    }

    fn rename(&mut self, from: &RelativePath, to: RelativePath) -> Result<(), PortError> {
        if !self.hit.load(Ordering::SeqCst)
            && from.as_str().ends_with(".tmp_write")
            && to == self.target
        {
            self.hit.store(true, Ordering::SeqCst);
            return Err(PortError::WriteFailed("injected".to_owned()));
        }
        self.delegate.rename(from, to)
    }

    fn delete(&mut self, path: &RelativePath) -> Result<(), PortError> {
        self.delegate.delete(path)
    }

    fn mkdir(&mut self, path: RelativePath) -> Result<(), PortError> {
        self.delegate.mkdir(path)
    }

    fn scan(&self) -> Vec<RelativePath> {
        self.delegate.scan()
    }
}

#[test]
fn failed_file_mutation_does_not_publish_an_event() {
    let directory = tempdir().unwrap();
    std::fs::write(directory.path().join("a.txt"), b"original").unwrap();
    let workspace_id = workspace_id(directory.path());
    let path = RelativePath::new("a.txt");
    let handle = wait_for_watcher(build_normal_engine(directory.path()), "fault readiness");
    let use_case = handle.workspace_event_use_case();
    let hit = Arc::new(AtomicBool::new(false));
    {
        let mut state = handle.state.write().unwrap();
        let delegate = std::mem::replace(&mut state.fs, Box::new(RealFs::new(directory.path())));
        state.fs = Box::new(FailBeforeRename {
            delegate,
            target: path,
            hit: hit.clone(),
        });
    }
    let subscriber_id = SubscriberId::new("failed-mutation".to_owned()).unwrap();
    use_case
        .register_subscriber(&workspace_id, subscriber_id.clone(), None)
        .unwrap();
    let (baseline_events, baseline_head) =
        replay_page(&*use_case, &workspace_id, &subscriber_id, None);
    let baseline_checkpoint = use_case
        .acknowledge(
            &workspace_id,
            &subscriber_id,
            baseline_head.expect("initial file"),
        )
        .unwrap();
    let mut registry = registry(&handle);

    let error = registry
        .call(
            "tower_create_file",
            json!({ "path": "a.txt", "content": "replacement" }),
            &core_engine::domain::NeverCancelled,
        )
        .unwrap_err();

    assert!(hit.load(Ordering::SeqCst));
    assert!(matches!(
        &error,
        ToolError::ExecutionFailed(message) if message == "I/O error: write failed: injected"
    ));
    assert!(std::fs::read(directory.path().join("a.txt")).unwrap() == b"original");
    teardown_engine(registry, use_case, handle);
    let store = crash_store(directory.path());
    assert_eq!(
        store.checkpoint(&workspace_id, &subscriber_id).unwrap(),
        Some(baseline_checkpoint)
    );
    assert_eq!(store.head_cursor(&workspace_id).unwrap(), baseline_head);
    assert_complete_events(
        &baseline_events,
        &store
            .replay_events(
                &workspace_id,
                None,
                std::num::NonZeroUsize::new(1000).unwrap(),
            )
            .unwrap(),
    );
}
