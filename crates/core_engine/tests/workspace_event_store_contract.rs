// Feature: 213
use std::io::Read;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use core_engine::{domain, ports};

#[path = "../src/adapters/workspace_event/mod.rs"]
mod workspace_event;

use core_engine::domain::{
    ContentHash, EventCursor, EventId, EventKind, EventOrigin, HistoryGapKind, RelativePath,
    ReplayOutcome, RetentionPolicy, SubscriberCheckpoint, SubscriberId, Timestamp, WorkspaceEvent,
    WorkspaceId,
};
use core_engine::ports::{
    LatestPathState, RetentionPlan, WorkspaceEventClockPort, WorkspaceEventService,
    WorkspaceEventServiceError, WorkspaceEventStoreError, WorkspaceEventStorePort,
    WorkspaceEventUseCase,
};
use workspace_event::{
    InMemoryWorkspaceEventStore, ReadCriticalSectionGate, SledFailureMode, SledWorkspaceEventStore,
    SystemClock,
};

type Store = dyn WorkspaceEventStorePort + Send + Sync;

enum BackendKind {
    Memory,
    Sled {
        _directory: tempfile::TempDir,
        path: PathBuf,
        db: Option<::sled::Db>,
    },
}

struct Backend {
    store: Option<Arc<Store>>,
    kind: BackendKind,
    read_gate: ReadCriticalSectionGate,
}

impl Backend {
    fn store(&self) -> Arc<Store> {
        Arc::clone(self.store.as_ref().expect("live contract store"))
    }

    fn reopen(&mut self) {
        let BackendKind::Sled { path, db, .. } = &mut self.kind else {
            return;
        };

        drop(self.store.take());
        drop(db.take());
        let reopened = ::sled::open(path).expect("reopen contract database");
        let store = SledWorkspaceEventStore::new(reopened.clone()).expect("reopen event store");
        *db = Some(reopened);
        self.store = Some(Arc::new(store));
    }

    fn sled_db(&self) -> Option<&::sled::Db> {
        match &self.kind {
            BackendKind::Memory => None,
            BackendKind::Sled { db, .. } => db.as_ref(),
        }
    }
}

fn memory_backend() -> Backend {
    let read_gate = ReadCriticalSectionGate::new();
    Backend {
        store: Some(Arc::new(
            InMemoryWorkspaceEventStore::with_read_critical_section_gate(read_gate.clone()),
        )),
        kind: BackendKind::Memory,
        read_gate,
    }
}

fn sled_backend() -> Backend {
    let read_gate = ReadCriticalSectionGate::new();
    let directory = tempfile::tempdir().expect("event store tempdir");
    let path = directory.path().join("events.sled");
    let db = ::sled::open(&path).expect("open contract database");
    let store =
        SledWorkspaceEventStore::with_read_critical_section_gate(db.clone(), read_gate.clone())
            .expect("create Sled event store");
    Backend {
        store: Some(Arc::new(store)),
        kind: BackendKind::Sled {
            _directory: directory,
            path,
            db: Some(db),
        },
        read_gate,
    }
}

fn workspace(seed: char) -> WorkspaceId {
    WorkspaceId::new(seed.to_string().repeat(64)).expect("deterministic workspace ID")
}

fn subscriber(value: &str) -> SubscriberId {
    SubscriberId::new(value.to_owned()).expect("deterministic subscriber ID")
}

fn cursor(value: u64) -> EventCursor {
    EventCursor::new(value).expect("non-zero event cursor")
}

fn cursor_value(value: EventCursor) -> u64 {
    serde_json::to_value(value)
        .expect("serialize cursor")
        .as_u64()
        .expect("cursor JSON number")
}

fn event(
    workspace_id: &WorkspaceId,
    value: u64,
    kind: EventKind,
    path: &str,
    version: Option<ContentHash>,
) -> WorkspaceEvent {
    let cursor = cursor(value);
    WorkspaceEvent {
        workspace_id: workspace_id.clone(),
        id: EventId::derive(workspace_id, cursor),
        cursor,
        kind,
        path: RelativePath::new(path),
        version,
        timestamp: Timestamp(1_700_000_000 + value),
        origin: match value % 3 {
            0 => EventOrigin::StartupReconciliation,
            1 => EventOrigin::TowerMutation,
            _ => EventOrigin::ExternalWatcher,
        },
    }
}

fn append(
    store: &Store,
    workspace_id: &WorkspaceId,
    value: u64,
    kind: EventKind,
    path: &str,
) -> WorkspaceEvent {
    let version = (kind != EventKind::Deleted).then(|| ContentHash::new([value as u8; 32]));
    let event = event(workspace_id, value, kind, path, version);
    commit(store, &event);
    event
}

fn commit(store: &Store, event: &WorkspaceEvent) {
    let state = LatestPathState {
        kind: event.kind,
        version: event.version,
        cursor: event.cursor,
    };
    let value = cursor_value(event.cursor);
    let expected_head = (value > 1).then(|| cursor(value - 1));
    store
        .append_event(&event.workspace_id, expected_head, event, &state)
        .expect("append contract event");
}

fn append_with_retry(store: &Store, workspace_id: &WorkspaceId, path: &str) -> WorkspaceEvent {
    loop {
        let head = store.head_cursor(workspace_id).expect("read append head");
        let value = head.map_or(1, |head| cursor_value(head) + 1);
        let event = event(
            workspace_id,
            value,
            EventKind::Updated,
            path,
            Some(ContentHash::new([value as u8; 32])),
        );
        let state = LatestPathState {
            kind: event.kind,
            version: event.version,
            cursor: event.cursor,
        };
        match store.append_event(workspace_id, head, &event, &state) {
            Ok(()) => return event,
            Err(WorkspaceEventStoreError::Conflict) => {}
            Err(error) => panic!("append failed: {error:?}"),
        }
    }
}

fn checkpoint(
    workspace_id: &WorkspaceId,
    subscriber_id: &SubscriberId,
    delivered: Option<u64>,
    acknowledged: Option<u64>,
    last_activity: u64,
) -> SubscriberCheckpoint {
    SubscriberCheckpoint {
        workspace_id: workspace_id.clone(),
        subscriber_id: subscriber_id.clone(),
        delivered_cursor: delivered.map(cursor),
        acknowledged_cursor: acknowledged.map(cursor),
        last_activity: Timestamp(last_activity),
    }
}

fn install_checkpoint(store: &Store, value: &SubscriberCheckpoint) {
    store
        .compare_and_set_checkpoint(&value.workspace_id, None, Some(value))
        .expect("install checkpoint");
}

fn replay_all(store: &Store, workspace_id: &WorkspaceId) -> Vec<WorkspaceEvent> {
    store
        .replay_events(
            workspace_id,
            None,
            NonZeroUsize::new(1_024).expect("positive replay limit"),
        )
        .expect("replay all events")
}

#[derive(Debug, PartialEq)]
struct ObservableStoreState {
    events: Vec<WorkspaceEvent>,
    checkpoints: Vec<SubscriberCheckpoint>,
    head: Option<EventCursor>,
    oldest_available: Option<EventCursor>,
    latest_path_state: Option<LatestPathState>,
}

fn observable_store_state(
    store: &Store,
    workspace_id: &WorkspaceId,
    path: &RelativePath,
) -> ObservableStoreState {
    ObservableStoreState {
        events: replay_all(store, workspace_id),
        checkpoints: store.checkpoints(workspace_id).expect("state checkpoints"),
        head: store.head_cursor(workspace_id).expect("state head"),
        oldest_available: store
            .oldest_available_cursor(workspace_id)
            .expect("state oldest cursor"),
        latest_path_state: store
            .latest_path_state(workspace_id, path)
            .expect("state latest path"),
    }
}

fn committed_events_replay_in_cursor_order(make: fn() -> Backend) {
    let backend = make();
    let store = backend.store();
    let workspace_id = workspace('a');
    let first = append(
        store.as_ref(),
        &workspace_id,
        1,
        EventKind::Created,
        "src/lib.rs",
    );
    let mut second = event(
        &workspace_id,
        2,
        EventKind::Updated,
        "src/lib.rs",
        Some(ContentHash::new([2; 32])),
    );
    // A backwards clock adjustment must not reorder committed changes.
    second.timestamp = Timestamp(first.timestamp.0 - 1);
    commit(store.as_ref(), &second);
    let third = append(
        store.as_ref(),
        &workspace_id,
        3,
        EventKind::Created,
        "README.md",
    );

    assert_eq!(
        replay_all(store.as_ref(), &workspace_id),
        vec![first, second, third]
    );
    assert_eq!(store.head_cursor(&workspace_id).unwrap(), Some(cursor(3)));
    assert_eq!(
        store.oldest_available_cursor(&workspace_id).unwrap(),
        Some(cursor(1))
    );
    assert_eq!(
        store
            .latest_path_state(&workspace_id, &RelativePath::new("src/lib.rs"))
            .unwrap(),
        Some(LatestPathState {
            kind: EventKind::Updated,
            version: Some(ContentHash::new([2; 32])),
            cursor: cursor(2),
        })
    );

    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time after epoch")
        .as_secs();
    let observed = SystemClock::new().now_utc().0;
    let after = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time after epoch")
        .as_secs();
    assert!((before..=after).contains(&observed));
}

fn unacknowledged_events_replay_with_stable_ids(make: fn() -> Backend) {
    let mut backend = make();
    let workspace_id = workspace('b');
    let subscriber_id = subscriber("indexer");
    let expected = {
        let store = backend.store();
        let first = append(
            store.as_ref(),
            &workspace_id,
            1,
            EventKind::Created,
            "src/main.rs",
        );
        let second = append(
            store.as_ref(),
            &workspace_id,
            2,
            EventKind::Updated,
            "src/main.rs",
        );
        let checkpoint = checkpoint(&workspace_id, &subscriber_id, Some(2), None, 42);
        install_checkpoint(store.as_ref(), &checkpoint);
        (vec![first, second], checkpoint)
    };

    backend.reopen();
    let store = backend.store();
    assert_eq!(replay_all(store.as_ref(), &workspace_id), expected.0);
    assert_eq!(
        store.checkpoint(&workspace_id, &subscriber_id).unwrap(),
        Some(expected.1)
    );
}

fn subscriber_checkpoints_advance_independently(make: fn() -> Backend) {
    let backend = make();
    let store = backend.store();
    let workspace_id = workspace('c');
    for value in 1..=4 {
        append(
            store.as_ref(),
            &workspace_id,
            value,
            EventKind::Updated,
            "src/lib.rs",
        );
    }
    let alpha = subscriber("alpha");
    let beta = subscriber("beta");
    let alpha_initial = checkpoint(&workspace_id, &alpha, Some(2), Some(1), 10);
    let beta_initial = checkpoint(&workspace_id, &beta, Some(3), Some(2), 11);
    install_checkpoint(store.as_ref(), &alpha_initial);
    install_checkpoint(store.as_ref(), &beta_initial);

    let alpha_advanced = checkpoint(&workspace_id, &alpha, Some(4), Some(3), 12);
    store
        .compare_and_set_checkpoint(&workspace_id, Some(&alpha_initial), Some(&alpha_advanced))
        .unwrap();

    assert_eq!(
        store.checkpoint(&workspace_id, &alpha).unwrap(),
        Some(alpha_advanced.clone())
    );
    assert_eq!(
        store.checkpoint(&workspace_id, &beta).unwrap(),
        Some(beta_initial.clone())
    );
    assert_eq!(
        store.checkpoints(&workspace_id).unwrap(),
        vec![alpha_advanced, beta_initial]
    );
}

fn acknowledgements_are_monotonic_and_idempotent(make: fn() -> Backend) {
    let backend = make();
    let store = backend.store();
    let workspace_id = workspace('d');
    for value in 1..=4 {
        append(
            store.as_ref(),
            &workspace_id,
            value,
            EventKind::Updated,
            "src/lib.rs",
        );
    }
    let subscriber_id = subscriber("consumer");
    let initial = checkpoint(&workspace_id, &subscriber_id, Some(4), Some(2), 20);
    let advanced = checkpoint(&workspace_id, &subscriber_id, Some(4), Some(4), 21);
    install_checkpoint(store.as_ref(), &initial);
    store
        .compare_and_set_checkpoint(&workspace_id, Some(&initial), Some(&advanced))
        .unwrap();
    store
        .compare_and_set_checkpoint(&workspace_id, Some(&advanced), Some(&advanced))
        .unwrap();

    let stale = store.compare_and_set_checkpoint(&workspace_id, Some(&initial), Some(&initial));
    assert_eq!(stale, Err(WorkspaceEventStoreError::Conflict));
    assert_eq!(
        store.checkpoint(&workspace_id, &subscriber_id).unwrap(),
        Some(advanced)
    );
}

fn retention_reports_a_gap_with_recovery_cursor(make: fn() -> Backend) {
    let backend = make();
    let store = backend.store();
    let workspace_id = workspace('e');
    let expired = subscriber("expired");

    let empty = store
        .apply_retention(
            &workspace_id,
            &RetentionPlan {
                expected_head: None,
                retain_from: None,
                remove_subscribers: Vec::new(),
            },
        )
        .unwrap();
    assert_eq!(empty.retained_events, 0);
    assert_eq!(empty.oldest_available_cursor, None);

    struct FixedClock;
    impl WorkspaceEventClockPort for FixedClock {
        fn now_utc(&self) -> Timestamp {
            Timestamp(100)
        }
    }
    let service = WorkspaceEventService::new(
        Arc::clone(&store),
        Arc::new(FixedClock),
        RetentionPolicy::new(2, 2, 60).unwrap(),
    );
    service
        .register_subscriber(&workspace_id, expired.clone(), None)
        .unwrap();
    assert!(
        matches!(service.replay_from_recovery(&workspace_id,&expired,None,1).unwrap(),
        ReplayOutcome::Page(page) if page.events.is_empty() && page.next_cursor.is_none() && !page.has_more)
    );
    store
        .compare_and_set_checkpoint(
            &workspace_id,
            store.checkpoint(&workspace_id, &expired).unwrap().as_ref(),
            None,
        )
        .unwrap();
    for (value, kind, path) in [
        (1, EventKind::Created, "src/lib.rs"),
        (2, EventKind::Updated, "src/lib.rs"),
        (3, EventKind::Created, "src/main.rs"),
        (4, EventKind::Deleted, "src/lib.rs"),
    ] {
        append(store.as_ref(), &workspace_id, value, kind, path);
    }
    let recovery_subscriber = subscriber("recovery-from-one");
    service
        .register_subscriber(&workspace_id, recovery_subscriber.clone(), None)
        .unwrap();
    assert!(matches!(
        service.replay_from_recovery(&workspace_id, &recovery_subscriber, Some(cursor(1)), 10),
        Ok(ReplayOutcome::Page(page))
            if page.events.iter().map(|event| event.cursor).collect::<Vec<_>>()
                == vec![cursor(1), cursor(2), cursor(3), cursor(4)]
    ));
    let expired_checkpoint = checkpoint(&workspace_id, &expired, Some(2), Some(1), 1);
    install_checkpoint(store.as_ref(), &expired_checkpoint);

    let report = store
        .apply_retention(
            &workspace_id,
            &RetentionPlan {
                expected_head: Some(cursor(4)),
                retain_from: Some(cursor(3)),
                remove_subscribers: vec![expired.clone()],
            },
        )
        .unwrap();
    assert_eq!(report.retained_events, 2);
    assert_eq!(report.removed_events, 2);
    assert_eq!(report.oldest_available_cursor, Some(cursor(3)));
    assert_eq!(report.head_cursor, Some(cursor(4)));
    assert_eq!(store.checkpoint(&workspace_id, &expired).unwrap(), None);
    assert_eq!(
        store
            .replay_events(
                &workspace_id,
                Some(cursor(2)),
                NonZeroUsize::new(10).unwrap(),
            )
            .unwrap()
            .iter()
            .map(|event| event.cursor)
            .collect::<Vec<_>>(),
        vec![cursor(3), cursor(4)]
    );
    assert_eq!(
        store
            .latest_path_state(&workspace_id, &RelativePath::new("src/lib.rs"))
            .unwrap(),
        Some(LatestPathState {
            kind: EventKind::Deleted,
            version: None,
            cursor: cursor(4),
        })
    );

    service
        .register_subscriber(&workspace_id, expired.clone(), None)
        .unwrap();
    assert!(matches!(
        service.replay(&workspace_id, &expired, Some(cursor(1)), 10),
        Ok(ReplayOutcome::Gap(gap))
            if gap.kind == HistoryGapKind::HistoryPruned
                && gap.recovery_cursor == Some(cursor(3))
    ));
    let before = store.checkpoints(&workspace_id).unwrap();
    assert!(
        matches!(service.replay_from_recovery(&workspace_id,&expired,Some(cursor(1)),10).unwrap(),
        ReplayOutcome::Gap(gap) if gap.kind==HistoryGapKind::HistoryPruned && gap.recovery_cursor==Some(cursor(3)))
    );
    assert_eq!(store.checkpoints(&workspace_id).unwrap(), before);
    let recovered = service
        .replay_from_recovery(&workspace_id, &expired, Some(cursor(3)), 10)
        .unwrap();
    assert!(matches!(
        recovered,
        ReplayOutcome::Page(page)
            if page.events.iter().map(|event| event.cursor).collect::<Vec<_>>()
                == vec![cursor(3), cursor(4)]
    ));
}

fn subscriber_state_remains_bounded(make: fn() -> Backend) {
    let backend = make();
    let store = backend.store();
    let workspace_id = workspace('f');
    let first = checkpoint(&workspace_id, &subscriber("first"), None, None, 1);
    let second = checkpoint(&workspace_id, &subscriber("second"), None, None, 2);
    let third = checkpoint(&workspace_id, &subscriber("third"), None, None, 3);
    install_checkpoint(store.as_ref(), &first);
    install_checkpoint(store.as_ref(), &second);
    install_checkpoint(store.as_ref(), &third);

    let report = store
        .apply_retention(
            &workspace_id,
            &RetentionPlan {
                expected_head: None,
                retain_from: None,
                remove_subscribers: vec![first.subscriber_id.clone()],
            },
        )
        .unwrap();
    assert_eq!(report.retained_subscribers, 2);
    assert_eq!(report.removed_subscribers, 1);
    assert_eq!(
        store.checkpoints(&workspace_id).unwrap(),
        vec![second.clone(), third.clone()]
    );

    struct AdmissionClock;
    impl WorkspaceEventClockPort for AdmissionClock {
        fn now_utc(&self) -> Timestamp {
            Timestamp(10)
        }
    }
    let service = WorkspaceEventService::new(
        Arc::clone(&store),
        Arc::new(AdmissionClock),
        RetentionPolicy::new(2, 2, 5).unwrap(),
    );
    let admitted = service
        .register_subscriber(&workspace_id, subscriber("new"), None)
        .unwrap();
    assert_eq!(store.checkpoints(&workspace_id).unwrap(), [admitted]);
}

fn concurrent_readers_do_not_block_event_appends(make: fn() -> Backend) {
    const READERS: usize = 100;

    let backend = make();
    let store = backend.store();
    let workspace_id = workspace('1');
    append(
        store.as_ref(),
        &workspace_id,
        1,
        EventKind::Created,
        "src/lib.rs",
    );
    let gate = backend.read_gate.clone();
    gate.arm(READERS);
    let mut readers = Vec::with_capacity(READERS);
    for _ in 0..READERS {
        let store = Arc::clone(&store);
        let workspace_id = workspace_id.clone();
        readers.push(thread::spawn(move || {
            store.head_cursor(&workspace_id).expect("concurrent read")
        }));
    }
    if !gate.wait_until_entered(READERS, Duration::from_secs(1)) {
        gate.release();
        panic!("all 100 readers must enter the store read critical section");
    }

    let (writer_tx, writer_rx) = mpsc::channel();
    let writer_store = Arc::clone(&store);
    let writer_workspace = workspace_id.clone();
    let writer = thread::spawn(move || {
        let event = append(
            writer_store.as_ref(),
            &writer_workspace,
            2,
            EventKind::Updated,
            "src/lib.rs",
        );
        let report = writer_store
            .apply_retention(
                &writer_workspace,
                &RetentionPlan {
                    expected_head: Some(event.cursor),
                    retain_from: Some(event.cursor),
                    remove_subscribers: Vec::new(),
                },
            )
            .expect("prune while readers are held");
        writer_tx
            .send((event, report))
            .expect("writer completion signal");
    });
    let outcome = writer_rx.recv_timeout(Duration::from_secs(1));
    gate.release();
    let (event, report) = outcome.expect("append and retention complete before deadline");
    writer.join().expect("writer thread");
    assert_eq!(event.cursor, cursor(2));
    assert_eq!(report.removed_events, 1);
    assert_eq!(report.retained_events, 1);
    assert_eq!(replay_all(store.as_ref(), &workspace_id), vec![event]);
    for reader in readers {
        assert_eq!(reader.join().expect("reader thread"), Some(cursor(1)));
    }
}

fn concurrent_replay_acknowledgement_retention_and_appends_preserve_order(make: fn() -> Backend) {
    let backend = make();
    let store = backend.store();
    let workspace_id = workspace('2');
    for value in 1..=4 {
        append(
            store.as_ref(),
            &workspace_id,
            value,
            if value == 1 {
                EventKind::Created
            } else {
                EventKind::Updated
            },
            "src/lib.rs",
        );
    }
    let survivor_id = subscriber("survivor");
    let expired_id = subscriber("expired");
    let survivor = checkpoint(&workspace_id, &survivor_id, Some(4), Some(2), 10);
    let expired = checkpoint(&workspace_id, &expired_id, Some(2), Some(1), 1);
    install_checkpoint(store.as_ref(), &survivor);
    install_checkpoint(store.as_ref(), &expired);

    let start = Arc::new(Barrier::new(5));
    let replay_before_writes = Arc::new(Barrier::new(3));
    let writes_before_retention = Arc::new(Barrier::new(3));

    let replay_thread = {
        let store = Arc::clone(&store);
        let workspace_id = workspace_id.clone();
        let start = Arc::clone(&start);
        let replay_before_writes = Arc::clone(&replay_before_writes);
        thread::spawn(move || {
            start.wait();
            let replayed = store
                .replay_events(
                    &workspace_id,
                    Some(cursor(2)),
                    NonZeroUsize::new(10).unwrap(),
                )
                .expect("concurrent replay");
            replay_before_writes.wait();
            replayed
        })
    };
    // An append can invalidate Sled's whole-workspace CAS. Exercise the
    // service's bounded checkpoint retry while keeping the timestamp exact.
    struct FixedClock(Timestamp);
    impl WorkspaceEventClockPort for FixedClock {
        fn now_utc(&self) -> Timestamp {
            self.0
        }
    }

    let service = Arc::new(WorkspaceEventService::new(
        Arc::clone(&store),
        Arc::new(FixedClock(Timestamp(11))),
        RetentionPolicy::new(2, 2, 60).unwrap(),
    ));
    let acknowledgement_thread = {
        let service = Arc::clone(&service);
        let workspace_id = workspace_id.clone();
        let survivor_id = survivor_id.clone();
        let start = Arc::clone(&start);
        let replay_before_writes = Arc::clone(&replay_before_writes);
        let writes_before_retention = Arc::clone(&writes_before_retention);
        thread::spawn(move || {
            start.wait();
            replay_before_writes.wait();
            let acknowledged = service
                .acknowledge(&workspace_id, &survivor_id, cursor(4))
                .expect("concurrent acknowledgement");
            writes_before_retention.wait();
            acknowledged
        })
    };
    let append_thread = {
        let store = Arc::clone(&store);
        let workspace_id = workspace_id.clone();
        let start = Arc::clone(&start);
        let replay_before_writes = Arc::clone(&replay_before_writes);
        let writes_before_retention = Arc::clone(&writes_before_retention);
        thread::spawn(move || {
            start.wait();
            replay_before_writes.wait();
            let event = append_with_retry(store.as_ref(), &workspace_id, "src/lib.rs");
            writes_before_retention.wait();
            event
        })
    };
    let retention_thread = {
        let store = Arc::clone(&store);
        let workspace_id = workspace_id.clone();
        let start = Arc::clone(&start);
        let writes_before_retention = Arc::clone(&writes_before_retention);
        thread::spawn(move || {
            start.wait();
            writes_before_retention.wait();
            store
                .apply_retention(
                    &workspace_id,
                    &RetentionPlan {
                        expected_head: Some(cursor(5)),
                        retain_from: Some(cursor(4)),
                        remove_subscribers: vec![expired_id],
                    },
                )
                .expect("concurrent retention")
        })
    };

    start.wait();
    let replayed = replay_thread.join().expect("replay thread");
    assert_eq!(
        replayed
            .iter()
            .map(|event| event.cursor)
            .collect::<Vec<_>>(),
        vec![cursor(3), cursor(4)]
    );
    let acknowledged = acknowledgement_thread
        .join()
        .expect("acknowledgement thread");
    let survivor = checkpoint(&workspace_id, &survivor_id, Some(4), Some(4), 11);
    assert_eq!(acknowledged, survivor);
    assert_eq!(
        append_thread.join().expect("append thread").cursor,
        cursor(5)
    );
    retention_thread.join().expect("retention thread");

    assert_eq!(
        replay_all(store.as_ref(), &workspace_id)
            .iter()
            .map(|event| event.cursor)
            .collect::<Vec<_>>(),
        vec![cursor(4), cursor(5)]
    );
    assert_eq!(store.head_cursor(&workspace_id).unwrap(), Some(cursor(5)));
    assert_eq!(
        store.oldest_available_cursor(&workspace_id).unwrap(),
        Some(cursor(4))
    );
    assert_eq!(
        store.checkpoint(&workspace_id, &survivor_id).unwrap(),
        Some(survivor)
    );
    assert_eq!(
        store
            .checkpoint(&workspace_id, &expired.subscriber_id)
            .unwrap(),
        None
    );

    assert!(matches!(
        service.replay(&workspace_id, &expired.subscriber_id, Some(cursor(1)), 10),
        Ok(ReplayOutcome::Gap(gap))
            if gap.kind == HistoryGapKind::SubscriberStateMissing
                && gap.recovery_cursor == Some(cursor(4))
    ));
}

fn workspace_event_history_is_isolated(make: fn() -> Backend) {
    let backend = make();
    let store = backend.store();
    let left = workspace('3');
    let right = workspace('4');
    let shared_subscriber = subscriber("shared-name");
    append(store.as_ref(), &left, 1, EventKind::Created, "left/path.rs");
    let left_event = append(store.as_ref(), &left, 2, EventKind::Deleted, "left/path.rs");
    let right_event = append(
        store.as_ref(),
        &right,
        1,
        EventKind::Updated,
        "right/path.rs",
    );
    let left_checkpoint = checkpoint(&left, &shared_subscriber, Some(2), Some(2), 1);
    let right_checkpoint = checkpoint(&right, &shared_subscriber, Some(1), None, 2);
    install_checkpoint(store.as_ref(), &left_checkpoint);
    install_checkpoint(store.as_ref(), &right_checkpoint);

    store
        .apply_retention(
            &left,
            &RetentionPlan {
                expected_head: Some(cursor(2)),
                retain_from: Some(cursor(2)),
                remove_subscribers: vec![shared_subscriber.clone()],
            },
        )
        .unwrap();

    assert_eq!(replay_all(store.as_ref(), &left), vec![left_event]);
    assert_eq!(replay_all(store.as_ref(), &right), vec![right_event]);
    assert_eq!(store.checkpoint(&left, &shared_subscriber).unwrap(), None);
    assert_eq!(
        store.checkpoint(&right, &shared_subscriber).unwrap(),
        Some(right_checkpoint)
    );
    assert_eq!(store.head_cursor(&left).unwrap(), Some(cursor(2)));
    assert_eq!(store.head_cursor(&right).unwrap(), Some(cursor(1)));
    assert_eq!(
        store.oldest_available_cursor(&left).unwrap(),
        Some(cursor(2))
    );
    assert_eq!(
        store.oldest_available_cursor(&right).unwrap(),
        Some(cursor(1))
    );
    assert_eq!(
        store
            .latest_path_state(&left, &RelativePath::new("left/path.rs"))
            .unwrap(),
        Some(LatestPathState {
            kind: EventKind::Deleted,
            version: None,
            cursor: cursor(2),
        })
    );
    assert_eq!(
        store
            .latest_path_state(&right, &RelativePath::new("right/path.rs"))
            .unwrap(),
        Some(LatestPathState {
            kind: EventKind::Updated,
            version: Some(ContentHash::new([1; 32])),
            cursor: cursor(1),
        })
    );
}

fn invalid_replay_and_acknowledgement_requests_preserve_state(make: fn() -> Backend) {
    assert_eq!(
        InMemoryWorkspaceEventStore::new()
            .head_cursor(&workspace('0'))
            .unwrap(),
        None
    );
    let backend = make();
    let store = backend.store();
    let workspace_id = workspace('5');
    let subscriber_id = subscriber("secret-token-subscriber");
    append(
        store.as_ref(),
        &workspace_id,
        1,
        EventKind::Created,
        "private/credentials.txt",
    );
    let initial = checkpoint(&workspace_id, &subscriber_id, Some(1), None, 10);
    install_checkpoint(store.as_ref(), &initial);
    let path = RelativePath::new("private/credentials.txt");
    let before = observable_store_state(store.as_ref(), &workspace_id, &path);

    let service = WorkspaceEventService::new(
        Arc::clone(&store),
        Arc::new(SystemClock::new()),
        RetentionPolicy::new(10, 10, 60).unwrap(),
    );
    assert_eq!(
        service.replay(&workspace_id, &subscriber_id, Some(cursor(2)), 10),
        Err(WorkspaceEventServiceError::CursorBeyondHead {
            requested: cursor(2),
            head: Some(cursor(1)),
        })
    );
    assert_eq!(
        service.acknowledge(&workspace_id, &subscriber_id, cursor(2)),
        Err(WorkspaceEventServiceError::AcknowledgementBeyondDelivered {
            requested: cursor(2),
            delivered: Some(cursor(1)),
        })
    );
    assert_eq!(
        observable_store_state(store.as_ref(), &workspace_id, &path),
        before
    );

    let mut forged = event(
        &workspace_id,
        2,
        EventKind::Updated,
        "private/credentials.txt",
        None,
    );
    forged.id = EventId::derive(&workspace_id, cursor(3));
    let state = LatestPathState {
        kind: forged.kind,
        version: None,
        cursor: forged.cursor,
    };
    assert_eq!(
        store.append_event(&workspace_id, Some(cursor(1)), &forged, &state),
        Err(WorkspaceEventStoreError::CorruptData)
    );
    let ahead = checkpoint(&workspace_id, &subscriber_id, Some(2), None, 11);
    assert_eq!(
        store.compare_and_set_checkpoint(&workspace_id, Some(&initial), Some(&ahead)),
        Err(WorkspaceEventStoreError::CorruptData)
    );
    let wrong_checkpoint = checkpoint(&workspace_id, &subscriber_id, Some(1), Some(1), 11);
    assert_eq!(
        store.compare_and_set_checkpoint(
            &workspace_id,
            Some(&wrong_checkpoint),
            Some(&wrong_checkpoint),
        ),
        Err(WorkspaceEventStoreError::Conflict)
    );
    assert_eq!(
        store.apply_retention(
            &workspace_id,
            &RetentionPlan {
                expected_head: None,
                retain_from: Some(cursor(1)),
                remove_subscribers: vec![subscriber_id.clone()],
            },
        ),
        Err(WorkspaceEventStoreError::Conflict)
    );
    assert_eq!(
        observable_store_state(store.as_ref(), &workspace_id, &path),
        before
    );

    if let Some(db) = backend.sled_db() {
        let mut captured_stderr = gag::BufferRedirect::stderr().expect("capture adapter logs");
        let mut adapter_errors = Vec::new();

        let open_error =
            SledWorkspaceEventStore::with_failure_mode(db.clone(), SledFailureMode::Open)
                .unwrap_err();
        assert_eq!(open_error, WorkspaceEventStoreError::ReadFailed);
        adapter_errors.push(open_error);
        let read_failure =
            SledWorkspaceEventStore::with_failure_mode(db.clone(), SledFailureMode::Read)
                .expect("read-failure store");
        let read_error = read_failure.head_cursor(&workspace_id).unwrap_err();
        assert_eq!(read_error, WorkspaceEventStoreError::ReadFailed);
        adapter_errors.push(read_error);

        let second = event(
            &workspace_id,
            2,
            EventKind::Updated,
            "serialized-event-secret/file-content-secret/diff-secret/credential-secret/token-secret",
            Some(ContentHash::new([2; 32])),
        );
        let second_state = LatestPathState {
            kind: second.kind,
            version: second.version,
            cursor: second.cursor,
        };
        let write_failure =
            SledWorkspaceEventStore::with_failure_mode(db.clone(), SledFailureMode::Write)
                .expect("write-failure store");
        let write_error = write_failure
            .append_event(&workspace_id, Some(cursor(1)), &second, &second_state)
            .unwrap_err();
        assert_eq!(write_error, WorkspaceEventStoreError::WriteFailed);
        adapter_errors.push(write_error);
        assert_eq!(
            observable_store_state(store.as_ref(), &workspace_id, &path),
            before,
            "a failed transaction must leave the complete state unchanged"
        );

        let flush_failure =
            SledWorkspaceEventStore::with_failure_mode(db.clone(), SledFailureMode::Flush)
                .expect("flush-failure store");
        let flush_error = flush_failure
            .append_event(&workspace_id, Some(cursor(1)), &second, &second_state)
            .unwrap_err();
        assert_eq!(flush_error, WorkspaceEventStoreError::DurabilityUncertain);
        adapter_errors.push(flush_error);
        assert_eq!(
            replay_all(store.as_ref(), &workspace_id),
            vec![before.events[0].clone(), second.clone()],
            "an uncertain durable outcome may publish, but never a partial state"
        );
        let conflict_error = store
            .append_event(&workspace_id, None, &second, &second_state)
            .unwrap_err();
        assert_eq!(conflict_error, WorkspaceEventStoreError::Conflict);
        adapter_errors.push(conflict_error);

        const VFS_TREE: &[u8] = b"contract-unrelated-vfs-content";
        const VFS_KEY: &[u8] = b"private-vfs-content-key";
        const VFS_VALUE: &[u8] = b"private-vfs-content-value";
        db.open_tree(VFS_TREE)
            .expect("open unrelated VFS content tree")
            .insert(VFS_KEY, VFS_VALUE)
            .expect("seed unrelated VFS content");
        let snapshot_store = SledWorkspaceEventStore::new(db.clone()).expect("snapshot store");
        let snapshot = snapshot_store
            .snapshot_event_tree()
            .expect("canonical event snapshot");
        assert!(!snapshot.is_empty());
        assert!(
            !snapshot
                .iter()
                .any(|(key, value)| key == VFS_KEY || value == VFS_VALUE),
            "event snapshot must not scan unrelated VFS content trees"
        );
        let tree_name = db
            .tree_names()
            .into_iter()
            .find(|name| {
                db.open_tree(name)
                    .ok()
                    .and_then(|tree| {
                        tree.iter()
                            .map(|item| item.map(|(key, value)| (key.to_vec(), value.to_vec())))
                            .collect::<Result<Vec<_>, _>>()
                            .ok()
                    })
                    .is_some_and(|entries| entries == snapshot)
            })
            .expect("event tree matching canonical snapshot");
        let tree = db.open_tree(tree_name).expect("open event tree");
        let (key, value) = &snapshot[0];
        let encoded = std::str::from_utf8(value).unwrap();
        for corrupted in [
            encoded.replace("private/credentials.txt", "../a.txt"),
            encoded.replace(r#""cursor":1"#, r#""cursor":0"#),
            encoded.replace(r#""delivered_cursor":1"#, r#""delivered_cursor":0"#),
            encoded.replace(r#""Updated""#, r#""Deleted""#),
            encoded.replacen(r#""Updated""#, r#""Created""#, 1),
            encoded.replace(r#""delivered_cursor":1"#, r#""delivered_cursor":3"#),
        ] {
            assert!(corrupted != encoded);
            tree.insert(key, corrupted.as_bytes()).unwrap();
            assert_eq!(
                store.head_cursor(&workspace_id),
                Err(WorkspaceEventStoreError::CorruptData)
            );
        }
        tree.insert(key, value.as_slice()).unwrap();
        const MALFORMED_KEY: &[u8] = b"raw-secret-key";
        tree.insert(MALFORMED_KEY, b"raw-secret-value".as_slice())
            .expect("inject malformed persisted key");
        tree.flush().expect("flush malformed persisted key");
        let malformed_key_error = store.head_cursor(&workspace_id).unwrap_err();
        assert_eq!(malformed_key_error, WorkspaceEventStoreError::CorruptData);
        adapter_errors.push(malformed_key_error);
        tree.remove(MALFORMED_KEY)
            .expect("remove malformed persisted key");
        tree.flush().expect("flush repaired event tree");
        const MALFORMED_VALUE: &[u8] = b"raw-secret-value serialized-event-secret \
            secret-token-subscriber file-content-secret diff-secret credential-secret \
            token-secret /absolute/private/workspace/root";
        for (key, _) in &snapshot {
            tree.insert(key, MALFORMED_VALUE)
                .expect("inject malformed persisted value");
        }
        tree.flush().expect("flush malformed persisted value");

        let error = store.head_cursor(&workspace_id).unwrap_err();
        assert_eq!(error, WorkspaceEventStoreError::CorruptData);
        adapter_errors.push(error);

        let diagnostics = adapter_errors
            .iter()
            .map(|error| format!("{error:?} {error}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut captured_logs = String::new();
        captured_stderr
            .read_to_string(&mut captured_logs)
            .expect("read captured adapter logs");
        for forbidden in [
            "raw-secret-key",
            "raw-secret-value",
            "serialized-event-secret",
            "secret-token-subscriber",
            "file-content-secret",
            "diff-secret",
            "credential-secret",
            "token-secret",
            "/absolute/private/workspace/root",
        ] {
            assert!(
                !diagnostics.contains(forbidden),
                "adapter errors must redact {forbidden}"
            );
            assert!(
                !captured_logs.contains(forbidden),
                "adapter logs must redact {forbidden}"
            );
        }
    }
}

macro_rules! contract_tests {
    ($make:path) => {
        #[test]
        fn committed_events_replay_in_cursor_order() {
            super::committed_events_replay_in_cursor_order($make);
        }

        #[test]
        fn unacknowledged_events_replay_with_stable_ids() {
            super::unacknowledged_events_replay_with_stable_ids($make);
        }

        #[test]
        fn subscriber_checkpoints_advance_independently() {
            super::subscriber_checkpoints_advance_independently($make);
        }

        #[test]
        fn acknowledgements_are_monotonic_and_idempotent() {
            super::acknowledgements_are_monotonic_and_idempotent($make);
        }

        #[test]
        fn retention_reports_a_gap_with_recovery_cursor() {
            super::retention_reports_a_gap_with_recovery_cursor($make);
        }

        #[test]
        fn subscriber_state_remains_bounded() {
            super::subscriber_state_remains_bounded($make);
        }

        #[test]
        fn concurrent_readers_do_not_block_event_appends() {
            super::concurrent_readers_do_not_block_event_appends($make);
        }

        #[test]
        fn concurrent_replay_acknowledgement_retention_and_appends_preserve_order() {
            super::concurrent_replay_acknowledgement_retention_and_appends_preserve_order($make);
        }

        #[test]
        fn workspace_event_history_is_isolated() {
            super::workspace_event_history_is_isolated($make);
        }

        #[test]
        fn invalid_replay_and_acknowledgement_requests_preserve_state() {
            super::invalid_replay_and_acknowledgement_requests_preserve_state($make);
        }
    };
}

mod memory {
    contract_tests!(super::memory_backend);
}

mod sled {
    contract_tests!(super::sled_backend);
}
