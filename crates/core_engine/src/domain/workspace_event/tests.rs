#[cfg(test)]
pub(crate) mod model {
    use std::collections::BTreeSet;

    use crate::domain::{
        ContentHash, EventCursor, EventId, EventKind, EventOrigin, HistoryGap, HistoryGapKind,
        RelativePath, ReplayOutcome, ReplayPage, RetentionLimit, RetentionPolicy,
        SubscriberCheckpoint, SubscriberId, Timestamp, WorkspaceEvent, WorkspaceEventDraft,
        WorkspaceEventError, WorkspaceId,
    };

    fn workspace_id() -> WorkspaceId {
        WorkspaceId::new("0".repeat(64)).expect("lowercase SHA-256 workspace ID")
    }

    fn cursor(value: u64) -> EventCursor {
        EventCursor::new(value).expect("non-zero event cursor")
    }

    fn draft(
        kind: EventKind,
        path: &str,
        version: Option<ContentHash>,
    ) -> Result<WorkspaceEventDraft, WorkspaceEventError> {
        WorkspaceEventDraft::new(
            kind,
            RelativePath::new(path),
            version,
            Timestamp(42),
            EventOrigin::TowerMutation,
        )
    }

    #[test]
    fn workspace_event_values_accept_valid_metadata() {
        let workspace_id = workspace_id();
        let cursor = cursor(1);
        let event_id = EventId::derive(&workspace_id, cursor);
        let reopened_id = EventId::derive(&workspace_id, cursor);
        let version = ContentHash::new([7; 32]);
        let draft = draft(EventKind::Created, "src/lib.rs", Some(version))
            .expect("normalized metadata should be accepted");

        assert_eq!(
            event_id.as_str(),
            "43d7dad8682248a442c51b5880128594d7aecb6b0a7c0d52b19c42262134366f"
        );
        assert_eq!(event_id, reopened_id);
        assert_eq!(draft.kind, EventKind::Created);
        assert_eq!(draft.path, RelativePath::new("src/lib.rs"));
        assert_eq!(draft.version, Some(version));
        assert_eq!(draft.timestamp, Timestamp(42));
        assert_eq!(draft.origin, EventOrigin::TowerMutation);

        let event = WorkspaceEvent {
            workspace_id: workspace_id.clone(),
            id: event_id,
            cursor,
            kind: draft.kind,
            path: draft.path,
            version: draft.version,
            timestamp: draft.timestamp,
            origin: draft.origin,
        };
        let serialized_event = serde_json::to_value(&event).expect("workspace metadata serializes");
        assert_eq!(
            serde_json::from_value::<WorkspaceEvent>(serialized_event.clone())
                .expect("derived event ID should survive reopen"),
            event
        );
        for caller_supplied_id in ["caller-supplied-id".to_owned(), "0".repeat(64)] {
            let mut tampered_event = serialized_event.clone();
            tampered_event["id"] = serde_json::Value::String(caller_supplied_id.clone());

            let error = serde_json::from_value::<WorkspaceEvent>(tampered_event)
                .expect_err("caller-supplied event IDs must be rejected");
            assert!(!error.to_string().contains(&caller_supplied_id));
        }
        let page = ReplayPage {
            events: vec![event.clone()],
            requested_after: None,
            next_cursor: Some(cursor),
            has_more: false,
        };
        let gap = HistoryGap {
            kind: HistoryGapKind::HistoryPruned,
            requested_after: Some(cursor),
            oldest_available: Some(cursor),
            recovery_cursor: Some(cursor),
        };
        let checkpoint = SubscriberCheckpoint {
            workspace_id,
            subscriber_id: SubscriberId::new("editor-session".to_owned())
                .expect("non-empty subscriber ID"),
            delivered_cursor: Some(cursor),
            acknowledged_cursor: Some(cursor),
            last_activity: Timestamp(43),
        };
        let policy =
            RetentionPolicy::new(10_000, 256, 2_592_000).expect("documented retention defaults");

        assert_eq!(page.events, vec![event]);
        assert_eq!(page.next_cursor, Some(cursor));
        assert!(!page.has_more);
        assert_eq!(ReplayOutcome::Page(page.clone()), ReplayOutcome::Page(page));
        assert_eq!(ReplayOutcome::Gap(gap.clone()), ReplayOutcome::Gap(gap));
        assert_ne!(
            HistoryGapKind::HistoryPruned,
            HistoryGapKind::SubscriberStateMissing
        );
        assert_eq!(checkpoint.delivered_cursor, checkpoint.acknowledged_cursor);
        assert_eq!(policy.retained_events.get(), 10_000);
        assert_eq!(policy.subscribers.get(), 256);
        assert_eq!(policy.inactivity_seconds.get(), 2_592_000);

        for invalid in [
            "0".repeat(63),
            "0".repeat(65),
            "A".repeat(64),
            "g".repeat(64),
        ] {
            assert_eq!(
                WorkspaceId::new(invalid).unwrap_err(),
                WorkspaceEventError::InvalidWorkspaceId
            );
        }
    }

    #[test]
    fn subscriber_identifiers_reject_empty_and_oversized_values() {
        assert!(serde_json::from_str::<SubscriberId>(r#""""#).is_err());
        assert!(serde_json::from_str::<WorkspaceId>(r#""invalid""#).is_err());
        let maximum = format!("{}a", "é".repeat(127));

        assert_eq!(maximum.len(), 255);
        SubscriberId::new(maximum).expect("255 UTF-8 bytes should be accepted");
        assert_eq!(
            SubscriberId::new(String::new()).unwrap_err(),
            WorkspaceEventError::SubscriberIdEmpty
        );
        assert_eq!(
            SubscriberId::new("x".repeat(256)).unwrap_err(),
            WorkspaceEventError::SubscriberIdTooLong { max_bytes: 255 }
        );
    }

    #[test]
    fn event_cursors_reject_zero_and_overflow() {
        assert!(serde_json::from_str::<EventCursor>("0").is_err());
        assert_eq!(
            EventCursor::new(0).unwrap_err(),
            WorkspaceEventError::EventCursorZero
        );
        assert_eq!(cursor(1).checked_next().unwrap(), cursor(2));
        assert_eq!(
            cursor(u64::MAX).checked_next().unwrap_err(),
            WorkspaceEventError::EventCursorOverflow
        );
    }

    #[test]
    fn workspace_event_paths_reject_non_normalized_and_escaping_values() {
        assert_eq!(
            draft(EventKind::Created, "src/./lib.rs", None).unwrap_err(),
            WorkspaceEventError::PathNotNormalized
        );
        for path in ["../outside.rs", "/absolute/outside.rs"] {
            assert_eq!(
                draft(EventKind::Created, path, None).unwrap_err(),
                WorkspaceEventError::PathEscapesWorkspace
            );
        }
    }

    #[test]
    fn persisted_event_tags_reject_unknown_kind_and_origin() {
        for (kind, tag) in [
            (EventKind::Created, "created"),
            (EventKind::Updated, "updated"),
            (EventKind::Deleted, "deleted"),
        ] {
            assert_eq!(kind.as_persisted_tag(), tag);
            assert_eq!(EventKind::from_persisted_tag(tag).unwrap(), kind);
        }
        for (origin, tag) in [
            (EventOrigin::TowerMutation, "tower_mutation"),
            (EventOrigin::ExternalWatcher, "external_watcher"),
            (EventOrigin::StartupReconciliation, "startup_reconciliation"),
        ] {
            assert_eq!(origin.as_persisted_tag(), tag);
            assert_eq!(EventOrigin::from_persisted_tag(tag).unwrap(), origin);
        }
        assert_eq!(
            EventKind::from_persisted_tag("renamed").unwrap_err(),
            WorkspaceEventError::UnknownEventKindTag
        );
        assert_eq!(
            EventOrigin::from_persisted_tag("transport").unwrap_err(),
            WorkspaceEventError::UnknownEventOriginTag
        );
    }

    #[test]
    fn delete_events_reject_versions_and_changes_preserve_available_versions() {
        let version = ContentHash::new([9; 32]);

        assert_eq!(
            draft(EventKind::Deleted, "removed.rs", Some(version)).unwrap_err(),
            WorkspaceEventError::DeleteEventHasVersion
        );
        for kind in [EventKind::Created, EventKind::Updated] {
            assert_eq!(
                draft(kind, "changed.rs", Some(version)).unwrap().version,
                Some(version)
            );
            assert_eq!(draft(kind, "changed.rs", None).unwrap().version, None);
        }
        assert_eq!(
            draft(EventKind::Deleted, "removed.rs", None)
                .expect("deletion without a version")
                .version,
            None
        );
    }

    #[test]
    fn retention_policy_rejects_zero_and_overflow_values() {
        let overflow = u64::from(u32::MAX) + 1;

        for (values, field) in [
            ((0, 1, 1), RetentionLimit::Events),
            ((1, 0, 1), RetentionLimit::Subscribers),
            ((1, 1, 0), RetentionLimit::InactivitySeconds),
        ] {
            assert_eq!(
                RetentionPolicy::new(values.0, values.1, values.2).unwrap_err(),
                WorkspaceEventError::RetentionLimitZero { field }
            );
        }
        for (values, field) in [
            ((overflow, 1, 1), RetentionLimit::Events),
            ((1, overflow, 1), RetentionLimit::Subscribers),
            ((1, 1, overflow), RetentionLimit::InactivitySeconds),
        ] {
            assert_eq!(
                RetentionPolicy::new(values.0, values.1, values.2).unwrap_err(),
                WorkspaceEventError::RetentionLimitOverflow { field }
            );
        }

        let maximum = RetentionPolicy::new(
            u64::from(u32::MAX),
            u64::from(u32::MAX),
            u64::from(u32::MAX),
        )
        .expect("u32::MAX is a valid non-zero bound");
        assert_eq!(maximum.retained_events.get(), u32::MAX);
        assert_eq!(maximum.subscribers.get(), u32::MAX);
        assert_eq!(maximum.inactivity_seconds.get(), u32::MAX);
    }

    #[test]
    fn workspace_event_metadata_excludes_contents_diffs_and_secrets() {
        let invalid_workspace = "credential=workspace-secret".to_owned();
        let oversized_subscriber = "subscriber-token".repeat(20);
        let unknown_kind = "diff=private-source-content";
        let unknown_origin = "token=origin-secret";
        let absolute_path = "/home/private/credentials.txt";
        let version = ContentHash::new([3; 32]);
        let event = WorkspaceEvent {
            workspace_id: workspace_id(),
            id: EventId::derive(&workspace_id(), cursor(1)),
            cursor: cursor(1),
            kind: EventKind::Updated,
            path: RelativePath::new("src/public.rs"),
            version: Some(version),
            timestamp: Timestamp(7),
            origin: EventOrigin::ExternalWatcher,
        };
        let serialized = serde_json::to_value(event).expect("workspace metadata serializes");
        let keys = serialized
            .as_object()
            .expect("workspace event is an object")
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>();

        assert_eq!(
            keys,
            [
                "cursor",
                "id",
                "kind",
                "origin",
                "path",
                "timestamp",
                "version",
                "workspace_id",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect()
        );

        let errors = [
            WorkspaceId::new(invalid_workspace.clone()).unwrap_err(),
            SubscriberId::new(String::new()).unwrap_err(),
            SubscriberId::new(oversized_subscriber.clone()).unwrap_err(),
            EventCursor::new(0).unwrap_err(),
            cursor(u64::MAX).checked_next().unwrap_err(),
            draft(EventKind::Created, "src/./private.rs", None).unwrap_err(),
            draft(EventKind::Created, absolute_path, None).unwrap_err(),
            draft(EventKind::Deleted, "private.rs", Some(version)).unwrap_err(),
            EventKind::from_persisted_tag(unknown_kind).unwrap_err(),
            EventOrigin::from_persisted_tag(unknown_origin).unwrap_err(),
            RetentionPolicy::new(0, 1, 1).unwrap_err(),
            RetentionPolicy::new(u64::from(u32::MAX) + 1, 1, 1).unwrap_err(),
        ];
        let diagnostics = errors
            .iter()
            .flat_map(|error| [error.to_string(), format!("{error:?}")])
            .collect::<Vec<_>>()
            .join("\n");

        let expected = [
            "InvalidWorkspaceId",
            "SubscriberIdEmpty",
            "SubscriberIdTooLong { max_bytes: 255 }",
            "EventCursorZero",
            "EventCursorOverflow",
            "PathNotNormalized",
            "PathEscapesWorkspace",
            "DeleteEventHasVersion",
            "UnknownEventKindTag",
            "UnknownEventOriginTag",
            "RetentionLimitZero { field: Events }",
            "RetentionLimitOverflow { field: Events }",
        ];
        assert_eq!(
            errors.iter().map(ToString::to_string).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            errors
                .iter()
                .map(|error| format!("{error:?}"))
                .collect::<Vec<_>>(),
            expected
        );

        for protected in [
            invalid_workspace.as_str(),
            oversized_subscriber.as_str(),
            unknown_kind,
            unknown_origin,
            absolute_path,
            "workspace-secret",
            "private-source-content",
            "origin-secret",
            "credentials.txt",
        ] {
            assert!(!diagnostics.contains(protected));
        }
    }
}

#[cfg(test)]
pub(crate) mod service {
    use std::{
        collections::VecDeque,
        num::NonZeroUsize,
        sync::{
            Arc, Mutex,
            atomic::{AtomicU64, Ordering},
        },
    };

    use crate::{
        domain::{
            ContentHash, EventCursor, EventId, EventKind, EventOrigin, HistoryGap, HistoryGapKind,
            RelativePath, ReplayOutcome, ReplayPage, RetentionPolicy, SubscriberCheckpoint,
            SubscriberId, Timestamp, WorkspaceEvent, WorkspaceEventDraft, WorkspaceEventError,
            WorkspaceId,
        },
        ports::workspace_event::{
            LatestPathState, RetentionPlan, RetentionReport, WorkspaceEventClockPort,
            WorkspaceEventService, WorkspaceEventServiceError, WorkspaceEventStoreError,
            WorkspaceEventStorePort, WorkspaceEventUseCase,
        },
    };

    #[derive(Clone, PartialEq, Eq, Debug, Default)]
    struct StoreState {
        events: Vec<WorkspaceEvent>,
        checkpoints: Vec<SubscriberCheckpoint>,
    }

    #[derive(Default)]
    struct Faults {
        head: VecDeque<WorkspaceEventStoreError>,
        oldest: VecDeque<WorkspaceEventStoreError>,
        latest: VecDeque<WorkspaceEventStoreError>,
        append: VecDeque<WorkspaceEventStoreError>,
        replay: VecDeque<WorkspaceEventStoreError>,
        checkpoint: VecDeque<WorkspaceEventStoreError>,
        checkpoints: VecDeque<WorkspaceEventStoreError>,
        checkpoint_cas: VecDeque<WorkspaceEventStoreError>,
        retention: VecDeque<WorkspaceEventStoreError>,
    }

    #[derive(Clone, Copy)]
    enum FaultPoint {
        Head,
        Oldest,
        Latest,
        Append,
        Replay,
        Checkpoint,
        Checkpoints,
        CheckpointCas,
        Retention,
    }

    #[derive(Default)]
    struct Calls {
        head: usize,
        oldest: usize,
        latest: usize,
        append: usize,
        replay: usize,
        checkpoint: usize,
        checkpoints: usize,
        checkpoint_cas: usize,
        retention: usize,
    }

    #[derive(Default)]
    struct FakeStore {
        state: Mutex<StoreState>,
        faults: Mutex<Faults>,
        calls: Mutex<Calls>,
        retain_from_on_replay: Mutex<Option<EventCursor>>,
    }

    impl FakeStore {
        fn snapshot(&self) -> StoreState {
            self.state.lock().expect("store state lock").clone()
        }

        fn seed_events(&self, events: Vec<WorkspaceEvent>) {
            self.state.lock().expect("store state lock").events = events;
        }

        fn seed_checkpoints(&self, checkpoints: Vec<SubscriberCheckpoint>) {
            self.state.lock().expect("store state lock").checkpoints = checkpoints;
        }

        fn retain_from_on_next_replay(&self, cursor: EventCursor) {
            *self
                .retain_from_on_replay
                .lock()
                .expect("replay retention lock") = Some(cursor);
        }

        fn fail_once(&self, point: FaultPoint, error: WorkspaceEventStoreError) {
            let mut faults = self.faults.lock().expect("fault lock");
            match point {
                FaultPoint::Head => &mut faults.head,
                FaultPoint::Oldest => &mut faults.oldest,
                FaultPoint::Latest => &mut faults.latest,
                FaultPoint::Append => &mut faults.append,
                FaultPoint::Replay => &mut faults.replay,
                FaultPoint::Checkpoint => &mut faults.checkpoint,
                FaultPoint::Checkpoints => &mut faults.checkpoints,
                FaultPoint::CheckpointCas => &mut faults.checkpoint_cas,
                FaultPoint::Retention => &mut faults.retention,
            }
            .push_back(error);
        }

        fn fail_repeatedly(
            &self,
            point: FaultPoint,
            error: WorkspaceEventStoreError,
            count: usize,
        ) {
            for _ in 0..count {
                self.fail_once(point, error);
            }
        }

        fn append_calls(&self) -> usize {
            self.calls.lock().expect("call lock").append
        }

        fn head_calls(&self) -> usize {
            self.calls.lock().expect("call lock").head
        }

        fn latest_calls(&self) -> usize {
            self.calls.lock().expect("call lock").latest
        }

        fn replay_calls(&self) -> usize {
            self.calls.lock().expect("call lock").replay
        }

        fn checkpoint_cas_calls(&self) -> usize {
            self.calls.lock().expect("call lock").checkpoint_cas
        }

        fn checkpoint_calls(&self) -> usize {
            self.calls.lock().expect("call lock").checkpoint
        }

        fn checkpoints_calls(&self) -> usize {
            self.calls.lock().expect("call lock").checkpoints
        }

        fn retention_calls(&self) -> usize {
            self.calls.lock().expect("call lock").retention
        }

        fn pop_fault(
            faults: &mut VecDeque<WorkspaceEventStoreError>,
        ) -> Result<(), WorkspaceEventStoreError> {
            match faults.pop_front() {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }
    }

    impl WorkspaceEventStorePort for FakeStore {
        fn head_cursor(
            &self,
            _workspace_id: &WorkspaceId,
        ) -> Result<Option<EventCursor>, WorkspaceEventStoreError> {
            self.calls.lock().expect("call lock").head += 1;
            Self::pop_fault(&mut self.faults.lock().expect("fault lock").head)?;
            Ok(self
                .state
                .lock()
                .expect("store state lock")
                .events
                .last()
                .map(|event| event.cursor))
        }

        fn oldest_available_cursor(
            &self,
            _workspace_id: &WorkspaceId,
        ) -> Result<Option<EventCursor>, WorkspaceEventStoreError> {
            self.calls.lock().expect("call lock").oldest += 1;
            Self::pop_fault(&mut self.faults.lock().expect("fault lock").oldest)?;
            Ok(self
                .state
                .lock()
                .expect("store state lock")
                .events
                .first()
                .map(|event| event.cursor))
        }

        fn latest_path_state(
            &self,
            _workspace_id: &WorkspaceId,
            path: &RelativePath,
        ) -> Result<Option<LatestPathState>, WorkspaceEventStoreError> {
            self.calls.lock().expect("call lock").latest += 1;
            Self::pop_fault(&mut self.faults.lock().expect("fault lock").latest)?;
            Ok(self
                .state
                .lock()
                .expect("store state lock")
                .events
                .iter()
                .rev()
                .find(|event| &event.path == path)
                .map(|event| LatestPathState {
                    kind: event.kind,
                    version: event.version,
                    cursor: event.cursor,
                }))
        }

        fn append_event(
            &self,
            _workspace_id: &WorkspaceId,
            expected_head: Option<EventCursor>,
            event: &WorkspaceEvent,
            latest_path_state: &LatestPathState,
        ) -> Result<(), WorkspaceEventStoreError> {
            self.calls.lock().expect("call lock").append += 1;
            Self::pop_fault(&mut self.faults.lock().expect("fault lock").append)?;
            let mut state = self.state.lock().expect("store state lock");
            if state.events.last().map(|stored| stored.cursor) != expected_head {
                return Err(WorkspaceEventStoreError::Conflict);
            }
            assert_eq!(latest_path_state.kind, event.kind);
            assert_eq!(latest_path_state.version, event.version);
            assert_eq!(latest_path_state.cursor, event.cursor);
            state.events.push(event.clone());
            Ok(())
        }

        fn replay_events(
            &self,
            _workspace_id: &WorkspaceId,
            cursor: Option<EventCursor>,
            limit: NonZeroUsize,
        ) -> Result<Vec<WorkspaceEvent>, WorkspaceEventStoreError> {
            self.calls.lock().expect("call lock").replay += 1;
            Self::pop_fault(&mut self.faults.lock().expect("fault lock").replay)?;
            let mut state = self.state.lock().expect("store state lock");
            if let Some(retain_from) = self
                .retain_from_on_replay
                .lock()
                .expect("replay retention lock")
                .take()
            {
                state.events.retain(|event| event.cursor >= retain_from);
            }
            Ok(state
                .events
                .iter()
                .filter(|event| cursor.is_none_or(|cursor| event.cursor > cursor))
                .take(limit.get())
                .cloned()
                .collect())
        }

        fn checkpoint(
            &self,
            workspace_id: &WorkspaceId,
            subscriber_id: &SubscriberId,
        ) -> Result<Option<SubscriberCheckpoint>, WorkspaceEventStoreError> {
            self.calls.lock().expect("call lock").checkpoint += 1;
            Self::pop_fault(&mut self.faults.lock().expect("fault lock").checkpoint)?;
            Ok(self
                .state
                .lock()
                .expect("store state lock")
                .checkpoints
                .iter()
                .find(|checkpoint| {
                    &checkpoint.workspace_id == workspace_id
                        && &checkpoint.subscriber_id == subscriber_id
                })
                .cloned())
        }

        fn checkpoints(
            &self,
            workspace_id: &WorkspaceId,
        ) -> Result<Vec<SubscriberCheckpoint>, WorkspaceEventStoreError> {
            self.calls.lock().expect("call lock").checkpoints += 1;
            Self::pop_fault(&mut self.faults.lock().expect("fault lock").checkpoints)?;
            Ok(self
                .state
                .lock()
                .expect("store state lock")
                .checkpoints
                .iter()
                .filter(|checkpoint| &checkpoint.workspace_id == workspace_id)
                .cloned()
                .collect())
        }

        fn compare_and_set_checkpoint(
            &self,
            workspace_id: &WorkspaceId,
            expected: Option<&SubscriberCheckpoint>,
            replacement: Option<&SubscriberCheckpoint>,
        ) -> Result<(), WorkspaceEventStoreError> {
            self.calls.lock().expect("call lock").checkpoint_cas += 1;
            Self::pop_fault(&mut self.faults.lock().expect("fault lock").checkpoint_cas)?;
            let mut state = self.state.lock().expect("store state lock");
            let subscriber_id = expected
                .map(|checkpoint| &checkpoint.subscriber_id)
                .or_else(|| replacement.map(|checkpoint| &checkpoint.subscriber_id))
                .expect("checkpoint CAS has an expected or replacement value");
            let position = state.checkpoints.iter().position(|checkpoint| {
                &checkpoint.workspace_id == workspace_id
                    && &checkpoint.subscriber_id == subscriber_id
            });
            let current = position.map(|position| &state.checkpoints[position]);
            if current != expected {
                return Err(WorkspaceEventStoreError::Conflict);
            }
            match (position, replacement) {
                (Some(position), Some(checkpoint)) => {
                    state.checkpoints[position] = checkpoint.clone();
                }
                (Some(position), None) => {
                    state.checkpoints.remove(position);
                }
                (None, Some(checkpoint)) => state.checkpoints.push(checkpoint.clone()),
                (None, None) => {}
            }
            Ok(())
        }

        fn apply_retention(
            &self,
            workspace_id: &WorkspaceId,
            plan: &RetentionPlan,
        ) -> Result<RetentionReport, WorkspaceEventStoreError> {
            self.calls.lock().expect("call lock").retention += 1;
            Self::pop_fault(&mut self.faults.lock().expect("fault lock").retention)?;
            let mut state = self.state.lock().expect("store state lock");
            let head = state.events.last().map(|event| event.cursor);
            if head != plan.expected_head {
                return Err(WorkspaceEventStoreError::Conflict);
            }
            let old_events = state.events.len() as u64;
            state.events.retain(|event| {
                plan.retain_from
                    .is_none_or(|retain_from| event.cursor >= retain_from)
            });
            let old_checkpoints = state.checkpoints.len() as u64;
            state.checkpoints.retain(|checkpoint| {
                &checkpoint.workspace_id != workspace_id
                    || !plan.remove_subscribers.contains(&checkpoint.subscriber_id)
            });
            Ok(RetentionReport {
                retained_events: state.events.len() as u64,
                removed_events: old_events - state.events.len() as u64,
                retained_subscribers: state.checkpoints.len() as u64,
                removed_subscribers: old_checkpoints - state.checkpoints.len() as u64,
                oldest_available_cursor: state.events.first().map(|event| event.cursor),
                head_cursor: head,
            })
        }
    }

    struct FakeClock(AtomicU64);

    impl FakeClock {
        fn new(now: u64) -> Self {
            Self(AtomicU64::new(now))
        }

        fn set(&self, now: u64) {
            self.0.store(now, Ordering::SeqCst);
        }
    }

    impl WorkspaceEventClockPort for FakeClock {
        fn now_utc(&self) -> Timestamp {
            Timestamp(self.0.load(Ordering::SeqCst))
        }
    }

    struct Harness {
        service: WorkspaceEventService,
        store: Arc<FakeStore>,
        clock: Arc<FakeClock>,
        workspace: WorkspaceId,
    }

    impl Harness {
        fn new(policy: RetentionPolicy) -> Self {
            let store = Arc::new(FakeStore::default());
            let clock = Arc::new(FakeClock::new(100));
            let service = WorkspaceEventService::new(store.clone(), clock.clone(), policy);
            Self {
                service,
                store,
                clock,
                workspace: workspace_id(),
            }
        }

        fn seed_independent_checkpoints(&self) {
            self.store.seed_checkpoints(vec![
                checkpoint(
                    &self.workspace,
                    &subscriber("independent-a"),
                    Some(cursor(1)),
                    None,
                    95,
                ),
                checkpoint(
                    &self.workspace,
                    &subscriber("independent-b"),
                    Some(cursor(2)),
                    Some(cursor(1)),
                    96,
                ),
            ]);
        }

        fn seeded() -> Self {
            let harness = Self::standard();
            harness.record(EventKind::Created, "a.rs", Some(version(1)));
            harness.record(EventKind::Created, "b.rs", Some(version(2)));
            harness.seed_independent_checkpoints();
            harness
        }

        fn standard() -> Self {
            Self::new(RetentionPolicy::new(100, 100, 100).expect("valid policy"))
        }

        fn record(
            &self,
            kind: EventKind,
            path: &str,
            version: Option<ContentHash>,
        ) -> Option<WorkspaceEvent> {
            self.service
                .record(&self.workspace, draft(kind, path, version))
                .expect("record succeeds")
        }
    }

    fn workspace_id() -> WorkspaceId {
        WorkspaceId::new("1".repeat(64)).expect("valid workspace ID")
    }

    fn subscriber(value: &str) -> SubscriberId {
        SubscriberId::new(value.to_owned()).expect("valid subscriber ID")
    }

    fn cursor(value: u64) -> EventCursor {
        EventCursor::new(value).expect("non-zero cursor")
    }

    fn version(value: u8) -> ContentHash {
        ContentHash::new([value; 32])
    }

    fn draft(kind: EventKind, path: &str, version: Option<ContentHash>) -> WorkspaceEventDraft {
        WorkspaceEventDraft::new(
            kind,
            RelativePath::new(path),
            version,
            Timestamp(7),
            EventOrigin::TowerMutation,
        )
        .expect("valid draft")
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
            timestamp: Timestamp(value),
            origin: EventOrigin::TowerMutation,
        }
    }

    fn checkpoint(
        workspace_id: &WorkspaceId,
        subscriber_id: &SubscriberId,
        delivered: Option<EventCursor>,
        acknowledged: Option<EventCursor>,
        last_activity: u64,
    ) -> SubscriberCheckpoint {
        SubscriberCheckpoint {
            workspace_id: workspace_id.clone(),
            subscriber_id: subscriber_id.clone(),
            delivered_cursor: delivered,
            acknowledged_cursor: acknowledged,
            last_activity: Timestamp(last_activity),
        }
    }

    fn page(outcome: ReplayOutcome) -> ReplayPage {
        match outcome {
            ReplayOutcome::Page(page) => page,
            ReplayOutcome::Gap(gap) => panic!("expected page, got {gap:?}"),
        }
    }

    fn gap(outcome: ReplayOutcome) -> HistoryGap {
        match outcome {
            ReplayOutcome::Gap(gap) => gap,
            ReplayOutcome::Page(page) => panic!("expected gap, got {page:?}"),
        }
    }

    #[test]
    fn record_assigns_contiguous_cursors_and_stable_ids() {
        let harness = Harness::standard();
        let first = harness
            .record(EventKind::Created, "src/lib.rs", Some(version(1)))
            .expect("event is not suppressed");
        let head_before_conflict = harness.store.head_calls();
        let latest_before_conflict = harness.store.latest_calls();
        let append_before_conflict = harness.store.append_calls();
        harness
            .store
            .fail_once(FaultPoint::Append, WorkspaceEventStoreError::Conflict);
        let second = harness
            .record(EventKind::Updated, "src/lib.rs", Some(version(2)))
            .expect("event is not suppressed");

        assert_eq!(first.cursor, cursor(1));
        assert_eq!(second.cursor, cursor(2));
        assert_eq!(first.id, EventId::derive(&harness.workspace, cursor(1)));
        assert_eq!(second.id, EventId::derive(&harness.workspace, cursor(2)));
        assert_eq!(harness.store.append_calls(), 3);
        assert_eq!(harness.store.head_calls() - head_before_conflict, 2);
        assert_eq!(harness.store.latest_calls() - latest_before_conflict, 2);
        assert_eq!(harness.store.append_calls() - append_before_conflict, 2);
        assert_eq!(harness.store.snapshot().events, vec![first, second]);

        let overflow_store = Arc::new(FakeStore::default());
        overflow_store.seed_events(vec![event(
            &harness.workspace,
            u64::MAX,
            EventKind::Created,
            "overflow.rs",
            Some(version(3)),
        )]);
        let overflow_service = WorkspaceEventService::new(
            overflow_store.clone(),
            harness.clock.clone(),
            RetentionPolicy::new(1, 1, 1).expect("valid policy"),
        );
        let before = overflow_store.snapshot();
        assert_eq!(
            overflow_service
                .record(
                    &harness.workspace,
                    draft(EventKind::Updated, "overflow.rs", Some(version(4))),
                )
                .unwrap_err(),
            WorkspaceEventServiceError::Domain(WorkspaceEventError::EventCursorOverflow)
        );
        assert_eq!(overflow_store.snapshot(), before);
        assert_eq!(overflow_store.append_calls(), 0);
    }

    #[test]
    fn replay_is_stable_and_does_not_acknowledge() {
        let harness = Harness::standard();
        for value in 1..=3 {
            harness.record(
                if value == 1 {
                    EventKind::Created
                } else {
                    EventKind::Updated
                },
                "src/lib.rs",
                Some(version(value)),
            );
        }
        let subscriber = subscriber("editor");
        harness
            .service
            .register_subscriber(&harness.workspace, subscriber.clone(), None)
            .expect("subscriber registration");

        let first = page(
            harness
                .service
                .replay(&harness.workspace, &subscriber, None, 2)
                .expect("first replay page"),
        );
        assert_eq!(
            first
                .events
                .iter()
                .map(|event| event.cursor)
                .collect::<Vec<_>>(),
            vec![cursor(1), cursor(2)]
        );
        assert_eq!(first.requested_after, None);
        assert_eq!(first.next_cursor, Some(cursor(2)));
        assert!(first.has_more);
        let delivered = harness
            .store
            .snapshot()
            .checkpoints
            .into_iter()
            .next()
            .expect("stored checkpoint");
        assert_eq!(delivered.delivered_cursor, Some(cursor(2)));
        assert_eq!(delivered.acknowledged_cursor, None);

        let second = page(
            harness
                .service
                .replay(&harness.workspace, &subscriber, first.next_cursor, 2)
                .expect("second replay page"),
        );
        assert_eq!(second.events.len(), 1);
        assert_eq!(second.events[0].cursor, cursor(3));
        assert!(!second.has_more);

        let before = harness.store.snapshot();
        let replay_calls = harness.store.replay_calls();
        assert_eq!(
            harness
                .service
                .replay(&harness.workspace, &subscriber, None, 0)
                .unwrap_err(),
            WorkspaceEventServiceError::InvalidReplayLimit
        );
        assert_eq!(harness.store.replay_calls(), replay_calls);
        assert_eq!(harness.store.snapshot(), before);
        assert_eq!(
            harness
                .service
                .replay(&harness.workspace, &subscriber, Some(cursor(4)), 1)
                .unwrap_err(),
            WorkspaceEventServiceError::CursorBeyondHead {
                requested: cursor(4),
                head: Some(cursor(3)),
            }
        );
        assert_eq!(harness.store.snapshot(), before);
    }

    #[test]
    fn subscriber_checkpoints_advance_independently() {
        let store_errors = [
            WorkspaceEventStoreError::ReadFailed,
            WorkspaceEventStoreError::CorruptData,
            WorkspaceEventStoreError::WriteFailed,
            WorkspaceEventStoreError::DurabilityUncertain,
        ];
        for error in store_errors {
            let failed_read = Harness::seeded();
            let failed_subscriber = subscriber("failed-read");
            failed_read.store.fail_once(FaultPoint::Checkpoint, error);
            let before = failed_read.store.snapshot();
            assert_eq!(
                failed_read
                    .service
                    .register_subscriber(&failed_read.workspace, failed_subscriber, None)
                    .unwrap_err(),
                WorkspaceEventServiceError::Store(error)
            );
            assert_eq!(failed_read.store.snapshot(), before);
            assert_eq!(failed_read.store.checkpoint_cas_calls(), 0);

            let failed_write = Harness::seeded();
            let failed_subscriber = subscriber("failed-write");
            failed_write
                .store
                .fail_once(FaultPoint::CheckpointCas, error);
            let before = failed_write.store.snapshot();
            assert_eq!(
                failed_write
                    .service
                    .register_subscriber(&failed_write.workspace, failed_subscriber, None)
                    .unwrap_err(),
                WorkspaceEventServiceError::Store(error)
            );
            assert_eq!(failed_write.store.snapshot(), before);
            assert_eq!(failed_write.store.checkpoint_cas_calls(), 1);
        }
        // A nine-method store must restore membership if eviction fails after insertion.
        let full = Harness::new(RetentionPolicy::new(10, 2, 100).unwrap());
        full.record(EventKind::Created, "a.rs", Some(version(1)));
        full.record(EventKind::Created, "b.rs", Some(version(2)));
        full.seed_independent_checkpoints();
        let before = full.store.snapshot();
        full.store
            .fail_once(FaultPoint::Retention, WorkspaceEventStoreError::WriteFailed);
        assert_eq!(
            full.service
                .register_subscriber(&full.workspace, subscriber("new"), None),
            Err(WorkspaceEventServiceError::Store(
                WorkspaceEventStoreError::WriteFailed
            ))
        );
        assert_eq!(full.store.snapshot(), before);
        full.service
            .register_subscriber(&full.workspace, subscriber("new"), None)
            .unwrap();
        let after = full.store.snapshot();
        assert_eq!(after.events, before.events);
        assert_eq!(after.checkpoints.len(), 2);
        assert!(after.checkpoints.contains(&before.checkpoints[1]));

        let harness = Harness::seeded();
        let alpha = subscriber("alpha");
        let beta = subscriber("beta");

        harness
            .store
            .fail_once(FaultPoint::Checkpoint, WorkspaceEventStoreError::ReadFailed);
        let before = harness.store.snapshot();
        assert_eq!(
            harness
                .service
                .register_subscriber(&harness.workspace, alpha.clone(), None)
                .unwrap_err(),
            WorkspaceEventServiceError::Store(WorkspaceEventStoreError::ReadFailed)
        );
        assert_eq!(harness.store.snapshot(), before);

        harness
            .service
            .register_subscriber(&harness.workspace, alpha.clone(), None)
            .expect("alpha registration");
        harness.store.fail_once(
            FaultPoint::CheckpointCas,
            WorkspaceEventStoreError::WriteFailed,
        );
        let before = harness.store.snapshot();
        assert_eq!(
            harness
                .service
                .register_subscriber(&harness.workspace, beta.clone(), Some(cursor(1)))
                .unwrap_err(),
            WorkspaceEventServiceError::Store(WorkspaceEventStoreError::WriteFailed)
        );
        assert_eq!(harness.store.snapshot(), before);

        harness.store.fail_once(
            FaultPoint::CheckpointCas,
            WorkspaceEventStoreError::Conflict,
        );
        let cas_before = harness.store.checkpoint_cas_calls();
        let checkpoint_before = harness.store.checkpoint_calls();
        harness
            .service
            .register_subscriber(&harness.workspace, beta.clone(), Some(cursor(1)))
            .expect("beta registration retries conflict");
        assert_eq!(harness.store.checkpoint_cas_calls() - cas_before, 2);
        assert_eq!(harness.store.checkpoint_calls() - checkpoint_before, 2);

        let exhausted = Harness::seeded();
        let exhausted_subscriber = subscriber("exhausted");
        exhausted.store.fail_repeatedly(
            FaultPoint::CheckpointCas,
            WorkspaceEventStoreError::Conflict,
            4,
        );
        let before = exhausted.store.snapshot();
        assert_eq!(
            exhausted
                .service
                .register_subscriber(&exhausted.workspace, exhausted_subscriber, None)
                .unwrap_err(),
            WorkspaceEventServiceError::Store(WorkspaceEventStoreError::Conflict)
        );
        assert_eq!(exhausted.store.checkpoint_cas_calls(), 4);
        assert_eq!(exhausted.store.snapshot(), before);
        page(
            harness
                .service
                .replay(&harness.workspace, &alpha, None, 1)
                .expect("alpha replay"),
        );
        let checkpoints = harness.store.snapshot().checkpoints;
        let alpha_checkpoint = checkpoints
            .iter()
            .find(|checkpoint| checkpoint.subscriber_id == alpha)
            .expect("alpha checkpoint");
        let beta_checkpoint = checkpoints
            .iter()
            .find(|checkpoint| checkpoint.subscriber_id == beta)
            .expect("beta checkpoint");
        assert_eq!(alpha_checkpoint.delivered_cursor, Some(cursor(1)));
        assert_eq!(alpha_checkpoint.acknowledged_cursor, None);
        assert_eq!(beta_checkpoint.delivered_cursor, Some(cursor(1)));
        assert_eq!(beta_checkpoint.acknowledged_cursor, Some(cursor(1)));

        // The same subscriber ID has independent progress in another workspace.
        // Use the public use case for its registration/delivery/acknowledgement,
        // then make a primary-workspace retention pass before comparing it.
        let other_workspace = WorkspaceId::new("2".repeat(64)).expect("valid other workspace");
        harness
            .service
            .register_subscriber(&other_workspace, alpha.clone(), None)
            .expect("other workspace registration");
        page(
            harness
                .service
                .replay(&other_workspace, &alpha, None, 1)
                .expect("other workspace delivery"),
        );
        harness
            .service
            .acknowledge(&other_workspace, &alpha, cursor(1))
            .expect("other workspace acknowledgement");
        let other_before = harness
            .store
            .snapshot()
            .checkpoints
            .into_iter()
            .find(|checkpoint| {
                checkpoint.workspace_id == other_workspace && checkpoint.subscriber_id == alpha
            })
            .expect("other workspace checkpoint");

        harness
            .service
            .acknowledge(&harness.workspace, &alpha, cursor(1))
            .expect("primary acknowledgement");
        harness
            .service
            .run_retention(&harness.workspace)
            .expect("primary retention");
        let other_after = harness
            .store
            .snapshot()
            .checkpoints
            .into_iter()
            .find(|checkpoint| {
                checkpoint.workspace_id == other_workspace && checkpoint.subscriber_id == alpha
            })
            .expect("other workspace checkpoint survives primary operations");
        assert_eq!(other_after, other_before);
    }

    #[test]
    fn acknowledgements_are_monotonic_idempotent_and_bounded_by_delivery() {
        let harness = Harness::standard();
        harness.record(EventKind::Created, "a.rs", Some(version(1)));
        harness.record(EventKind::Created, "b.rs", Some(version(2)));
        let subscriber = subscriber("editor");
        harness
            .service
            .register_subscriber(&harness.workspace, subscriber.clone(), None)
            .expect("subscriber registration");
        page(
            harness
                .service
                .replay(&harness.workspace, &subscriber, None, 2)
                .expect("deliver events"),
        );

        // Cursor 1 is delivered but not yet acknowledged, so this is a real CAS
        // transition.  Retrying an already acknowledged cursor would correctly be
        // a no-op and cannot prove conflict handling at the write boundary.
        let before_conflict = harness.store.snapshot();
        let checkpoint_before_conflict = harness.store.checkpoint_calls();
        let cas_before_conflict = harness.store.checkpoint_cas_calls();
        harness.store.fail_repeatedly(
            FaultPoint::CheckpointCas,
            WorkspaceEventStoreError::Conflict,
            4,
        );
        assert_eq!(
            harness
                .service
                .acknowledge(&harness.workspace, &subscriber, cursor(1))
                .unwrap_err(),
            WorkspaceEventServiceError::Store(WorkspaceEventStoreError::Conflict)
        );
        assert_eq!(
            harness.store.checkpoint_cas_calls() - cas_before_conflict,
            4,
            "persistent conflicts use the finite CAS retry bound"
        );
        assert_eq!(
            harness.store.checkpoint_calls() - checkpoint_before_conflict,
            4,
            "each conflict re-reads the current subscriber checkpoint"
        );
        assert_eq!(harness.store.snapshot(), before_conflict);

        let acknowledged = harness
            .service
            .acknowledge(&harness.workspace, &subscriber, cursor(2))
            .expect("acknowledge delivered event");
        assert_eq!(acknowledged.acknowledged_cursor, Some(cursor(2)));
        assert_eq!(
            harness
                .service
                .acknowledge(&harness.workspace, &subscriber, cursor(2))
                .expect("idempotent acknowledgement"),
            acknowledged
        );
        assert_eq!(
            harness
                .service
                .acknowledge(&harness.workspace, &subscriber, cursor(1))
                .expect("older acknowledgement cannot move backwards"),
            acknowledged
        );

        let before = harness.store.snapshot();
        assert_eq!(
            harness
                .service
                .acknowledge(&harness.workspace, &subscriber, cursor(3))
                .unwrap_err(),
            WorkspaceEventServiceError::AcknowledgementBeyondDelivered {
                requested: cursor(3),
                delivered: Some(cursor(2)),
            }
        );
        assert_eq!(harness.store.snapshot(), before);
    }

    #[test]
    fn replay_at_head_returns_empty_page_without_checkpoint_movement() {
        let harness = Harness::standard();
        let subscriber = subscriber("editor");
        harness
            .service
            .register_subscriber(&harness.workspace, subscriber.clone(), None)
            .expect("subscriber registration");
        let before_empty = harness.store.snapshot();
        let empty = page(
            harness
                .service
                .replay(&harness.workspace, &subscriber, None, 10)
                .expect("empty history replay"),
        );
        assert!(empty.events.is_empty());
        assert_eq!(empty.next_cursor, None);
        assert!(!empty.has_more);
        assert_eq!(harness.store.snapshot(), before_empty);

        harness.record(EventKind::Created, "a.rs", Some(version(1)));
        page(
            harness
                .service
                .replay(&harness.workspace, &subscriber, None, 10)
                .expect("deliver head"),
        );
        let before_head = harness.store.snapshot();
        let at_head = page(
            harness
                .service
                .replay(&harness.workspace, &subscriber, Some(cursor(1)), 10)
                .expect("replay at head"),
        );
        assert!(at_head.events.is_empty());
        assert_eq!(at_head.next_cursor, Some(cursor(1)));
        assert!(!at_head.has_more);
        assert_eq!(harness.store.snapshot(), before_head);
    }

    #[test]
    fn stale_history_and_expired_subscribers_return_recovery_gaps() {
        let harness = Harness::standard();
        harness.store.seed_events(
            (3..=5)
                .map(|value| {
                    event(
                        &harness.workspace,
                        value,
                        EventKind::Updated,
                        "a.rs",
                        Some(version(value as u8)),
                    )
                })
                .collect(),
        );
        let subscriber = subscriber("editor");
        harness
            .store
            .fail_once(FaultPoint::Oldest, WorkspaceEventStoreError::ReadFailed);
        let before = harness.store.snapshot();
        assert_eq!(
            harness
                .service
                .replay(&harness.workspace, &subscriber, None, 2)
                .unwrap_err(),
            WorkspaceEventServiceError::Store(WorkspaceEventStoreError::ReadFailed)
        );
        assert_eq!(harness.store.snapshot(), before);
        let missing = gap(harness
            .service
            .replay(&harness.workspace, &subscriber, None, 2)
            .expect("missing checkpoint is a gap"));
        assert_eq!(missing.kind, HistoryGapKind::SubscriberStateMissing);
        assert_eq!(missing.oldest_available, Some(cursor(3)));
        assert_eq!(missing.recovery_cursor, Some(cursor(3)));

        harness
            .service
            .register_subscriber(&harness.workspace, subscriber.clone(), None)
            .expect("explicit re-registration");
        let stale = gap(harness
            .service
            .replay(&harness.workspace, &subscriber, None, 2)
            .expect("ordinary stale replay is a gap"));
        assert_eq!(stale.kind, HistoryGapKind::HistoryPruned);
        assert_eq!(stale.recovery_cursor, Some(cursor(3)));

        let recovered = page(
            harness
                .service
                .replay_from_recovery(&harness.workspace, &subscriber, stale.recovery_cursor, 2)
                .expect("inclusive recovery replay"),
        );
        assert_eq!(
            recovered
                .events
                .iter()
                .map(|event| event.cursor)
                .collect::<Vec<_>>(),
            vec![cursor(3), cursor(4)]
        );
        assert_eq!(recovered.next_cursor, Some(cursor(4)));
        assert!(recovered.has_more);
        let recovered_checkpoint = harness
            .store
            .snapshot()
            .checkpoints
            .into_iter()
            .find(|checkpoint| checkpoint.subscriber_id == subscriber)
            .expect("recovery advances only this subscriber delivery");
        assert_eq!(recovered_checkpoint.delivered_cursor, Some(cursor(4)));
        assert_eq!(recovered_checkpoint.acknowledged_cursor, None);

        let continued = page(
            harness
                .service
                .replay(&harness.workspace, &subscriber, recovered.next_cursor, 2)
                .expect("ordinary replay continues after recovery"),
        );
        assert_eq!(
            continued
                .events
                .iter()
                .map(|event| event.cursor)
                .collect::<Vec<_>>(),
            vec![cursor(5)]
        );
        assert_eq!(continued.next_cursor, Some(cursor(5)));
        assert!(!continued.has_more);
        let continued_checkpoint = harness
            .store
            .snapshot()
            .checkpoints
            .into_iter()
            .find(|checkpoint| checkpoint.subscriber_id == subscriber)
            .expect("ordinary replay retains recovery checkpoint");
        assert_eq!(continued_checkpoint.delivered_cursor, Some(cursor(5)));
        assert_eq!(continued_checkpoint.acknowledged_cursor, None);

        harness.store.seed_events(
            (4..=5)
                .map(|value| {
                    event(
                        &harness.workspace,
                        value,
                        EventKind::Updated,
                        "a.rs",
                        Some(version(value as u8)),
                    )
                })
                .collect(),
        );
        let overtaken = gap(harness
            .service
            .replay_from_recovery(&harness.workspace, &subscriber, Some(cursor(3)), 2)
            .expect("overtaken recovery is a fresh gap"));
        assert_eq!(overtaken.kind, HistoryGapKind::HistoryPruned);
        assert_eq!(overtaken.oldest_available, Some(cursor(4)));
        assert_eq!(overtaken.recovery_cursor, Some(cursor(4)));

        for recovery in [false, true] {
            harness.store.seed_events(
                (3..=5)
                    .map(|value| {
                        event(
                            &harness.workspace,
                            value,
                            EventKind::Updated,
                            "a.rs",
                            Some(version(value as u8)),
                        )
                    })
                    .collect(),
            );
            let before_concurrent_prune = harness.store.snapshot();
            harness.store.retain_from_on_next_replay(cursor(4));
            let concurrently_overtaken = gap(if recovery {
                harness.service.replay_from_recovery(
                    &harness.workspace,
                    &subscriber,
                    Some(cursor(3)),
                    2,
                )
            } else {
                harness
                    .service
                    .replay(&harness.workspace, &subscriber, Some(cursor(3)), 2)
            }
            .expect("a concurrently overtaken request is a fresh gap"));
            assert_eq!(
                concurrently_overtaken,
                HistoryGap {
                    kind: HistoryGapKind::HistoryPruned,
                    requested_after: Some(cursor(3)),
                    oldest_available: Some(cursor(4)),
                    recovery_cursor: Some(cursor(4)),
                }
            );
            let after_concurrent_prune = harness.store.snapshot();
            assert_eq!(
                after_concurrent_prune.checkpoints, before_concurrent_prune.checkpoints,
                "an overtaken recovery must not advance delivery progress"
            );
        }
        let empty = Harness::standard();
        let empty_subscriber =
            SubscriberId::new("empty-history".to_owned()).expect("valid empty-history subscriber");
        empty
            .service
            .register_subscriber(&empty.workspace, empty_subscriber.clone(), None)
            .expect("empty history registration");
        let before_empty_recovery = empty.store.snapshot();
        let empty_recovery = page(
            empty
                .service
                .replay_from_recovery(&empty.workspace, &empty_subscriber, None, 2)
                .expect("empty history recovery is an empty page"),
        );
        assert!(empty_recovery.events.is_empty());
        assert_eq!(empty_recovery.next_cursor, None);
        assert!(!empty_recovery.has_more);
        assert_eq!(empty.store.snapshot(), before_empty_recovery);

        // Expiry runs before capacity eviction. Both removed subscribers return
        // explicit recovery gaps rather than inheriting the survivor's progress.
        let evicted = Harness::new(RetentionPolicy::new(10, 1, 1).expect("valid policy"));
        evicted.clock.set(10);
        evicted.store.seed_events(vec![event(
            &evicted.workspace,
            1,
            EventKind::Created,
            "a.rs",
            Some(version(1)),
        )]);
        let expired = SubscriberId::new("expired".to_owned()).expect("valid expired subscriber");
        let capacity_evicted =
            SubscriberId::new("alpha".to_owned()).expect("valid capacity subscriber");
        let survivor = SubscriberId::new("beta".to_owned()).expect("valid survivor subscriber");
        evicted.store.seed_checkpoints(vec![
            checkpoint(&evicted.workspace, &expired, Some(cursor(1)), None, 8),
            checkpoint(
                &evicted.workspace,
                &capacity_evicted,
                Some(cursor(1)),
                None,
                9,
            ),
            checkpoint(&evicted.workspace, &survivor, Some(cursor(1)), None, 9),
        ]);
        let before_expiry = evicted.store.snapshot();
        let missing = gap(evicted
            .service
            .replay(&evicted.workspace, &expired, None, 1)
            .unwrap());
        assert_eq!(missing.kind, HistoryGapKind::SubscriberStateMissing);
        assert_eq!(missing.recovery_cursor, Some(cursor(1)));
        assert_eq!(evicted.store.snapshot(), before_expiry);
        let report = evicted
            .service
            .run_retention(&evicted.workspace)
            .expect("retention removes expired then least-recently-active subscriber");
        assert_eq!(report.removed_subscribers, 2);
        for removed in [&expired, &capacity_evicted] {
            let removed_gap = gap(evicted
                .service
                .replay(&evicted.workspace, removed, None, 1)
                .expect("removed subscriber yields recovery gap"));
            assert_eq!(removed_gap.kind, HistoryGapKind::SubscriberStateMissing);
            assert_eq!(removed_gap.oldest_available, Some(cursor(1)));
            assert_eq!(removed_gap.recovery_cursor, Some(cursor(1)));
        }
    }

    #[test]
    fn retention_preserves_exact_suffix_and_untruncated_head() {
        let harness = Harness::new(RetentionPolicy::new(3, 2, 10).expect("valid retention policy"));
        harness.clock.set(100);
        harness.store.seed_events(
            (1..=5)
                .map(|value| {
                    event(
                        &harness.workspace,
                        value,
                        EventKind::Updated,
                        "a.rs",
                        Some(version(value as u8)),
                    )
                })
                .collect(),
        );
        let alpha = subscriber("alpha");
        let beta = subscriber("beta");
        let gamma = subscriber("gamma");
        let expired = subscriber("expired");
        harness.store.seed_checkpoints(vec![
            checkpoint(&harness.workspace, &alpha, Some(cursor(5)), None, 95),
            checkpoint(&harness.workspace, &beta, Some(cursor(5)), None, 95),
            checkpoint(&harness.workspace, &gamma, Some(cursor(5)), None, 96),
            checkpoint(&harness.workspace, &expired, Some(cursor(5)), None, 89),
        ]);

        harness.store.fail_once(
            FaultPoint::Checkpoints,
            WorkspaceEventStoreError::ReadFailed,
        );
        let before = harness.store.snapshot();
        assert_eq!(
            harness
                .service
                .run_retention(&harness.workspace)
                .unwrap_err(),
            WorkspaceEventServiceError::Store(WorkspaceEventStoreError::ReadFailed)
        );
        assert_eq!(harness.store.snapshot(), before);
        assert_eq!(harness.store.retention_calls(), 0);

        for error in [
            WorkspaceEventStoreError::CorruptData,
            WorkspaceEventStoreError::WriteFailed,
            WorkspaceEventStoreError::DurabilityUncertain,
        ] {
            harness.store.fail_once(FaultPoint::Checkpoints, error);
            assert_eq!(
                harness
                    .service
                    .run_retention(&harness.workspace)
                    .unwrap_err(),
                WorkspaceEventServiceError::Store(error)
            );
            assert_eq!(harness.store.snapshot(), before);
            assert_eq!(harness.store.retention_calls(), 0);
        }

        for error in [
            WorkspaceEventStoreError::ReadFailed,
            WorkspaceEventStoreError::CorruptData,
            WorkspaceEventStoreError::WriteFailed,
            WorkspaceEventStoreError::DurabilityUncertain,
        ] {
            let writes_before = harness.store.retention_calls();
            harness.store.fail_once(FaultPoint::Retention, error);
            assert_eq!(
                harness
                    .service
                    .run_retention(&harness.workspace)
                    .unwrap_err(),
                WorkspaceEventServiceError::Store(error)
            );
            assert_eq!(harness.store.snapshot(), before);
            assert_eq!(harness.store.retention_calls() - writes_before, 1);
        }

        let exhausted =
            Harness::new(RetentionPolicy::new(3, 2, 10).expect("valid exhausted retention policy"));
        exhausted.store.seed_events(
            (1..=5)
                .map(|value| {
                    event(
                        &exhausted.workspace,
                        value,
                        EventKind::Updated,
                        "exhausted.rs",
                        Some(version(value as u8)),
                    )
                })
                .collect(),
        );
        exhausted.seed_independent_checkpoints();
        exhausted.store.fail_repeatedly(
            FaultPoint::Retention,
            WorkspaceEventStoreError::Conflict,
            4,
        );
        let exhausted_before = exhausted.store.snapshot();
        assert_eq!(
            exhausted
                .service
                .run_retention(&exhausted.workspace)
                .unwrap_err(),
            WorkspaceEventServiceError::Store(WorkspaceEventStoreError::Conflict)
        );
        assert_eq!(exhausted.store.retention_calls(), 4);
        assert_eq!(exhausted.store.checkpoints_calls(), 4);
        assert_eq!(exhausted.store.snapshot(), exhausted_before);

        let checkpoints_before = harness.store.checkpoints_calls();
        let retention_before = harness.store.retention_calls();
        harness
            .store
            .fail_once(FaultPoint::Retention, WorkspaceEventStoreError::Conflict);
        let report = harness
            .service
            .run_retention(&harness.workspace)
            .expect("retention retries one conflict");
        assert_eq!(harness.store.retention_calls() - retention_before, 2);
        assert_eq!(harness.store.checkpoints_calls() - checkpoints_before, 2);
        assert_eq!(
            report,
            RetentionReport {
                retained_events: 3,
                removed_events: 2,
                retained_subscribers: 2,
                removed_subscribers: 2,
                oldest_available_cursor: Some(cursor(3)),
                head_cursor: Some(cursor(5)),
            }
        );
        let state = harness.store.snapshot();
        assert_eq!(
            state
                .events
                .iter()
                .map(|event| event.cursor)
                .collect::<Vec<_>>(),
            vec![cursor(3), cursor(4), cursor(5)]
        );
        assert_eq!(
            state
                .checkpoints
                .iter()
                .map(|checkpoint| checkpoint.subscriber_id.clone())
                .collect::<Vec<_>>(),
            vec![beta, gamma]
        );
    }

    #[test]
    fn duplicate_known_versions_and_deletes_are_suppressed_without_collapsing_lifecycle_changes() {
        let harness = Harness::standard();
        let created = harness
            .record(EventKind::Created, "a.rs", Some(version(1)))
            .expect("created event");
        assert_eq!(
            harness.record(EventKind::Updated, "a.rs", Some(version(1))),
            None
        );
        let unknown_one = harness
            .record(EventKind::Updated, "a.rs", None)
            .expect("unknown version is retained");
        let unknown_two = harness
            .record(EventKind::Updated, "a.rs", None)
            .expect("a second unknown version is retained");
        let changed = harness
            .record(EventKind::Updated, "a.rs", Some(version(2)))
            .expect("distinct version is retained");
        let deleted = harness
            .record(EventKind::Deleted, "a.rs", None)
            .expect("delete is retained");
        assert_eq!(harness.record(EventKind::Deleted, "a.rs", None), None);
        let recreated = harness
            .record(EventKind::Created, "a.rs", Some(version(2)))
            .expect("recreate after delete is retained");

        assert_eq!(
            [
                created,
                unknown_one,
                unknown_two,
                changed,
                deleted,
                recreated
            ]
            .map(|event| event.cursor),
            [
                cursor(1),
                cursor(2),
                cursor(3),
                cursor(4),
                cursor(5),
                cursor(6)
            ]
        );
        assert_eq!(harness.store.snapshot().events.len(), 6);
    }

    #[test]
    fn failed_record_replay_and_acknowledgement_preserve_state() {
        let store_errors = [
            WorkspaceEventStoreError::ReadFailed,
            WorkspaceEventStoreError::CorruptData,
            WorkspaceEventStoreError::WriteFailed,
            WorkspaceEventStoreError::DurabilityUncertain,
        ];

        for (invalid_draft, expected_error) in [
            (
                WorkspaceEventDraft {
                    kind: EventKind::Deleted,
                    path: RelativePath::new("invalid-delete.rs"),
                    version: Some(version(1)),
                    timestamp: Timestamp(7),
                    origin: EventOrigin::TowerMutation,
                },
                WorkspaceEventError::DeleteEventHasVersion,
            ),
            (
                WorkspaceEventDraft {
                    kind: EventKind::Created,
                    path: RelativePath::new("../escape.rs"),
                    version: Some(version(1)),
                    timestamp: Timestamp(7),
                    origin: EventOrigin::TowerMutation,
                },
                WorkspaceEventError::PathEscapesWorkspace,
            ),
        ] {
            let harness = Harness::standard();
            let before = harness.store.snapshot();
            assert_eq!(
                harness
                    .service
                    .record(&harness.workspace, invalid_draft)
                    .unwrap_err(),
                WorkspaceEventServiceError::Domain(expected_error)
            );
            assert_eq!(harness.store.snapshot(), before);
            assert_eq!(harness.store.head_calls(), 0);
            assert_eq!(harness.store.latest_calls(), 0);
            assert_eq!(harness.store.append_calls(), 0);
        }

        // Isolate every record boundary: queuing head and latest failures together
        // only proves that the first read failed.
        for error in store_errors {
            for point in [FaultPoint::Head, FaultPoint::Latest, FaultPoint::Append] {
                let harness = Harness::standard();
                harness.store.fail_once(point, error);
                let before = harness.store.snapshot();
                let append_before = harness.store.append_calls();
                assert_eq!(
                    harness
                        .service
                        .record(
                            &harness.workspace,
                            draft(EventKind::Created, "secret-path.rs", Some(version(1))),
                        )
                        .unwrap_err(),
                    WorkspaceEventServiceError::Store(error)
                );
                assert_eq!(harness.store.snapshot(), before);
                assert_eq!(
                    harness.store.append_calls() - append_before,
                    if matches!(point, FaultPoint::Append) {
                        1
                    } else {
                        0
                    },
                    "non-conflict failures do not retry writes"
                );
            }
        }

        let harness = Harness::standard();
        harness.record(EventKind::Created, "public.rs", Some(version(1)));
        let subscriber = subscriber("subscriber-secret");
        harness
            .service
            .register_subscriber(&harness.workspace, subscriber.clone(), None)
            .expect("subscriber registration");
        for error in store_errors {
            harness.store.fail_once(FaultPoint::Replay, error);
            let before = harness.store.snapshot();
            assert_eq!(
                harness
                    .service
                    .replay(&harness.workspace, &subscriber, None, 1)
                    .unwrap_err(),
                WorkspaceEventServiceError::Store(error)
            );
            assert_eq!(harness.store.snapshot(), before);
        }
        for error in store_errors {
            harness.store.fail_once(FaultPoint::Checkpoint, error);
            let before = harness.store.snapshot();
            assert_eq!(
                harness
                    .service
                    .replay(&harness.workspace, &subscriber, None, 1)
                    .unwrap_err(),
                WorkspaceEventServiceError::Store(error)
            );
            assert_eq!(harness.store.snapshot(), before);
        }
        for error in store_errors {
            harness.store.fail_once(FaultPoint::Replay, error);
            let before = harness.store.snapshot();
            assert_eq!(
                harness
                    .service
                    .replay_from_recovery(&harness.workspace, &subscriber, None, 1)
                    .unwrap_err(),
                WorkspaceEventServiceError::Store(error)
            );
            assert_eq!(harness.store.snapshot(), before);
        }
        page(
            harness
                .service
                .replay(&harness.workspace, &subscriber, None, 1)
                .expect("deliver event before acknowledgement failures"),
        );
        for error in store_errors {
            harness.store.fail_once(FaultPoint::CheckpointCas, error);
            let before = harness.store.snapshot();
            let cas_before = harness.store.checkpoint_cas_calls();
            assert_eq!(
                harness
                    .service
                    .acknowledge(&harness.workspace, &subscriber, cursor(1))
                    .unwrap_err(),
                WorkspaceEventServiceError::Store(error)
            );
            assert_eq!(harness.store.snapshot(), before);
            assert_eq!(harness.store.checkpoint_cas_calls() - cas_before, 1);
        }

        let replay_conflict_harness = Harness::standard();
        replay_conflict_harness.record(EventKind::Created, "replay.rs", Some(version(1)));
        let replay_subscriber = SubscriberId::new("replay-conflict".to_owned())
            .expect("valid replay conflict subscriber");
        replay_conflict_harness
            .service
            .register_subscriber(
                &replay_conflict_harness.workspace,
                replay_subscriber.clone(),
                None,
            )
            .expect("registration before replay CAS conflict");
        let replay_checkpoint_before = replay_conflict_harness.store.checkpoint_calls();
        let replay_calls_before = replay_conflict_harness.store.replay_calls();
        let replay_cas_before = replay_conflict_harness.store.checkpoint_cas_calls();
        replay_conflict_harness.store.fail_once(
            FaultPoint::CheckpointCas,
            WorkspaceEventStoreError::Conflict,
        );
        page(
            replay_conflict_harness
                .service
                .replay(
                    &replay_conflict_harness.workspace,
                    &replay_subscriber,
                    None,
                    1,
                )
                .expect("replay recomputes after one checkpoint conflict"),
        );
        assert_eq!(
            replay_conflict_harness.store.checkpoint_cas_calls() - replay_cas_before,
            2
        );
        assert_eq!(
            replay_conflict_harness.store.checkpoint_calls() - replay_checkpoint_before,
            2
        );
        assert_eq!(
            replay_conflict_harness.store.replay_calls() - replay_calls_before,
            2
        );

        for recovery in [false, true] {
            let exhausted = Harness::standard();
            exhausted.record(EventKind::Created, "exhausted.rs", Some(version(1)));
            let exhausted_subscriber = SubscriberId::new(
                if recovery {
                    "recovery-exhausted"
                } else {
                    "replay-exhausted"
                }
                .to_owned(),
            )
            .expect("valid exhausted subscriber");
            exhausted
                .service
                .register_subscriber(&exhausted.workspace, exhausted_subscriber.clone(), None)
                .expect("registration before replay conflict exhaustion");
            exhausted.store.fail_repeatedly(
                FaultPoint::CheckpointCas,
                WorkspaceEventStoreError::Conflict,
                4,
            );
            let before = exhausted.store.snapshot();
            let checkpoint_before = exhausted.store.checkpoint_calls();
            let replay_before = exhausted.store.replay_calls();
            let cas_before = exhausted.store.checkpoint_cas_calls();
            let result = if recovery {
                exhausted.service.replay_from_recovery(
                    &exhausted.workspace,
                    &exhausted_subscriber,
                    Some(cursor(1)),
                    1,
                )
            } else {
                exhausted
                    .service
                    .replay(&exhausted.workspace, &exhausted_subscriber, None, 1)
            };
            assert_eq!(
                result.unwrap_err(),
                WorkspaceEventServiceError::Store(WorkspaceEventStoreError::Conflict)
            );
            assert_eq!(exhausted.store.checkpoint_calls() - checkpoint_before, 4);
            assert_eq!(exhausted.store.replay_calls() - replay_before, 4);
            assert_eq!(exhausted.store.checkpoint_cas_calls() - cas_before, 4);
            assert_eq!(exhausted.store.snapshot(), before);
        }

        let conflict_harness = Harness::standard();
        conflict_harness.store.fail_repeatedly(
            FaultPoint::Append,
            WorkspaceEventStoreError::Conflict,
            4,
        );
        let before = conflict_harness.store.snapshot();
        let conflict_error = conflict_harness
            .service
            .record(
                &conflict_harness.workspace,
                draft(EventKind::Created, "public.rs", Some(version(1))),
            )
            .unwrap_err();
        assert_eq!(
            conflict_error,
            WorkspaceEventServiceError::Store(WorkspaceEventStoreError::Conflict)
        );
        assert_eq!(conflict_harness.store.append_calls(), 4);
        assert_eq!(conflict_harness.store.snapshot(), before);

        let sensitive_path =
            "draft-private-source-contents-diffs-credential-token-backend-key-backend-value.rs";
        let sensitive = [
            "draft-private-source",
            "contents",
            "diffs",
            "subscriber-secret",
            "credential",
            "token",
            "backend-key",
            "backend-value",
        ];
        let mut observed_errors = Vec::new();
        for error in store_errors {
            harness.store.fail_once(FaultPoint::Latest, error);
            observed_errors.push(
                harness
                    .service
                    .record(
                        &harness.workspace,
                        draft(EventKind::Created, sensitive_path, Some(version(2))),
                    )
                    .unwrap_err(),
            );
        }
        observed_errors.push(
            harness
                .service
                .replay(&harness.workspace, &subscriber, None, 0)
                .unwrap_err(),
        );
        observed_errors.push(
            harness
                .service
                .replay(&harness.workspace, &subscriber, Some(cursor(2)), 1)
                .unwrap_err(),
        );
        observed_errors.push(
            harness
                .service
                .acknowledge(&harness.workspace, &subscriber, cursor(2))
                .unwrap_err(),
        );
        observed_errors.push(conflict_error);

        let diagnostics = observed_errors
            .iter()
            .flat_map(|error| [error.to_string(), format!("{error:?}")])
            .collect::<Vec<_>>()
            .join("\n");
        for value in sensitive {
            assert!(!diagnostics.contains(value));
        }
    }
}
