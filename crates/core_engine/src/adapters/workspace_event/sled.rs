use std::num::NonZeroUsize;

use serde::{Deserialize, Serialize};

use crate::domain::{
    ContentHash, EventCursor, EventKind, RelativePath, SubscriberCheckpoint, SubscriberId,
    WorkspaceEvent, WorkspaceId,
};
use crate::ports::{
    LatestPathState, RetentionPlan, RetentionReport, WorkspaceEventStoreError,
    WorkspaceEventStorePort,
};

const EVENT_TREE: &str = "workspace_events_v1";
const WORKSPACE_TAG: u8 = 1;

fn report_failure(
    operation: &'static str,
    error: WorkspaceEventStoreError,
) -> WorkspaceEventStoreError {
    // Keep diagnostics deliberately structural: neither Sled's source error nor
    // operation inputs are safe to print because both can contain persisted
    // keys, values, subscriber data, or workspace paths.
    eprintln!("workspace event store {operation} failed: {error}");
    error
}

#[cfg(feature = "testing")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SledFailureMode {
    Open,
    Read,
    Write,
    Flush,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedWorkspaceState {
    events: Vec<WorkspaceEvent>,
    checkpoints: Vec<SubscriberCheckpoint>,
    latest_paths: Vec<PersistedLatestPath>,
    head: Option<EventCursor>,
    oldest: Option<EventCursor>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedLatestPath {
    path: RelativePath,
    kind: EventKind,
    version: Option<ContentHash>,
    cursor: EventCursor,
}

type ScannedState = (WorkspaceId, Vec<u8>, Vec<u8>, PersistedWorkspaceState);

impl PersistedLatestPath {
    fn state(&self) -> LatestPathState {
        LatestPathState {
            kind: self.kind,
            version: self.version,
            cursor: self.cursor,
        }
    }
}

#[derive(Debug)]
pub struct SledWorkspaceEventStore {
    db: sled::Db,
    tree: sled::Tree,
    #[cfg(feature = "testing")]
    read_gate: Option<super::ReadCriticalSectionGate>,
    #[cfg(feature = "testing")]
    failure: Option<SledFailureMode>,
}

impl SledWorkspaceEventStore {
    pub fn new(db: sled::Db) -> Result<Self, WorkspaceEventStoreError> {
        Self::open(
            db,
            #[cfg(feature = "testing")]
            None,
            #[cfg(feature = "testing")]
            None,
        )
    }

    #[cfg(feature = "testing")]
    pub fn with_read_critical_section_gate(
        db: sled::Db,
        gate: super::ReadCriticalSectionGate,
    ) -> Result<Self, WorkspaceEventStoreError> {
        Self::open(db, Some(gate), None)
    }

    #[cfg(feature = "testing")]
    pub fn with_failure_mode(
        db: sled::Db,
        failure: SledFailureMode,
    ) -> Result<Self, WorkspaceEventStoreError> {
        Self::open(db, None, Some(failure))
    }

    fn open(
        db: sled::Db,
        #[cfg(feature = "testing")] read_gate: Option<super::ReadCriticalSectionGate>,
        #[cfg(feature = "testing")] failure: Option<SledFailureMode>,
    ) -> Result<Self, WorkspaceEventStoreError> {
        #[cfg(feature = "testing")]
        if failure == Some(SledFailureMode::Open) {
            return Err(report_failure("open", WorkspaceEventStoreError::ReadFailed));
        }
        let tree = db
            .open_tree(EVENT_TREE)
            .map_err(|_| report_failure("open", WorkspaceEventStoreError::ReadFailed))?;
        Ok(Self {
            db,
            tree,
            #[cfg(feature = "testing")]
            read_gate,
            #[cfg(feature = "testing")]
            failure,
        })
    }

    #[cfg(feature = "testing")]
    #[allow(
        clippy::type_complexity,
        reason = "the frozen port contract exposes canonical raw Sled key/value pairs"
    )]
    pub fn snapshot_event_tree(&self) -> Result<Vec<(Vec<u8>, Vec<u8>)>, WorkspaceEventStoreError> {
        self.scan_states().map(|entries| {
            entries
                .into_iter()
                .map(|(_, key, value, _)| (key, value))
                .collect()
        })
    }

    #[allow(
        dead_code,
        reason = "the standalone store contract includes this adapter without the daemon"
    )]
    pub(crate) fn live_paths(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Vec<RelativePath>, WorkspaceEventStoreError> {
        self.read(workspace_id, |state| {
            state
                .latest_paths
                .iter()
                .filter(|latest| latest.kind != EventKind::Deleted)
                .map(|latest| latest.path.clone())
                .collect()
        })
    }

    fn scan_states(&self) -> Result<Vec<ScannedState>, WorkspaceEventStoreError> {
        #[cfg(feature = "testing")]
        if self.failure == Some(SledFailureMode::Read) {
            return Err(report_failure("read", WorkspaceEventStoreError::ReadFailed));
        }
        self.tree
            .iter()
            .map(|entry| {
                let (key, value) = entry
                    .map_err(|_| report_failure("read", WorkspaceEventStoreError::ReadFailed))?;
                let workspace_id = decode_workspace_key(&key)
                    .map_err(|error| report_failure("decode key", error))?;
                let state = decode_state(&workspace_id, &value)
                    .map_err(|error| report_failure("decode value", error))?;
                Ok((workspace_id, key.to_vec(), value.to_vec(), state))
            })
            .collect()
    }

    fn load_state(
        &self,
        workspace_id: &WorkspaceId,
        _gate_read: bool,
    ) -> Result<(Option<Vec<u8>>, PersistedWorkspaceState), WorkspaceEventStoreError> {
        let state = self
            .scan_states()?
            .into_iter()
            .find(|(stored_workspace, _, _, _)| stored_workspace == workspace_id)
            .map_or_else(
                || (None, PersistedWorkspaceState::default()),
                |(_, _, value, state)| (Some(value), state),
            );
        #[cfg(feature = "testing")]
        if _gate_read && let Some(gate) = &self.read_gate {
            gate.enter_and_wait();
        }
        Ok(state)
    }

    fn read<T>(
        &self,
        workspace_id: &WorkspaceId,
        read: impl FnOnce(&PersistedWorkspaceState) -> T,
    ) -> Result<T, WorkspaceEventStoreError> {
        let (_, state) = self.load_state(workspace_id, true)?;
        Ok(read(&state))
    }

    fn mutate<T>(
        &self,
        workspace_id: &WorkspaceId,
        mutate: impl FnOnce(&mut PersistedWorkspaceState) -> Result<T, WorkspaceEventStoreError>,
    ) -> Result<T, WorkspaceEventStoreError> {
        let (old_value, mut state) = self.load_state(workspace_id, false)?;
        let result = mutate(&mut state)?;
        canonicalize(&mut state);
        validate_state(workspace_id, &state)?;
        let new_value = serde_json::to_vec(&state)
            .map_err(|_| report_failure("encode", WorkspaceEventStoreError::WriteFailed))?;
        #[cfg(feature = "testing")]
        if self.failure == Some(SledFailureMode::Write) {
            return Err(report_failure(
                "write",
                WorkspaceEventStoreError::WriteFailed,
            ));
        }
        let key = workspace_key(workspace_id)?;
        let published = self
            .tree
            .compare_and_swap(key, old_value.as_deref(), Some(new_value.as_slice()))
            .map_err(|_| report_failure("write", WorkspaceEventStoreError::WriteFailed))?;
        if published.is_err() {
            return Err(WorkspaceEventStoreError::Conflict);
        }
        #[cfg(feature = "testing")]
        if self.failure == Some(SledFailureMode::Flush) {
            return Err(report_failure(
                "flush",
                WorkspaceEventStoreError::DurabilityUncertain,
            ));
        }
        self.db
            .flush()
            .map_err(|_| report_failure("flush", WorkspaceEventStoreError::DurabilityUncertain))?;
        Ok(result)
    }
}

impl crate::ports::workspace_event::CheckpointAdmission for SledWorkspaceEventStore {
    fn commit_admission(
        &self,
        expected: &[SubscriberCheckpoint],
        remove: &[SubscriberId],
        newcomer: &SubscriberCheckpoint,
    ) -> Result<(), WorkspaceEventStoreError> {
        self.mutate(&newcomer.workspace_id, |state| {
            super::memory::admit(&mut state.checkpoints, expected, remove, newcomer)
        })
    }
}

impl WorkspaceEventStorePort for SledWorkspaceEventStore {
    fn head_cursor(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Option<EventCursor>, WorkspaceEventStoreError> {
        self.read(workspace_id, |state| state.head)
    }

    fn oldest_available_cursor(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Option<EventCursor>, WorkspaceEventStoreError> {
        self.read(workspace_id, |state| state.oldest)
    }

    fn latest_path_state(
        &self,
        workspace_id: &WorkspaceId,
        path: &RelativePath,
    ) -> Result<Option<LatestPathState>, WorkspaceEventStoreError> {
        self.read(workspace_id, |state| {
            state
                .latest_paths
                .iter()
                .find(|latest| &latest.path == path)
                .map(PersistedLatestPath::state)
        })
    }

    fn append_event(
        &self,
        workspace_id: &WorkspaceId,
        expected_head: Option<EventCursor>,
        event: &WorkspaceEvent,
        latest_path_state: &LatestPathState,
    ) -> Result<(), WorkspaceEventStoreError> {
        super::memory::validate_append(workspace_id, expected_head, event, latest_path_state)?;
        self.mutate(workspace_id, |state| {
            if state.head != expected_head {
                return Err(WorkspaceEventStoreError::Conflict);
            }
            state.events.push(event.clone());
            state.head = Some(event.cursor);
            state.oldest.get_or_insert(event.cursor);
            state
                .latest_paths
                .retain(|latest| latest.path != event.path);
            state.latest_paths.push(PersistedLatestPath {
                path: event.path.clone(),
                kind: latest_path_state.kind,
                version: latest_path_state.version,
                cursor: latest_path_state.cursor,
            });
            Ok(())
        })
    }

    fn replay_events(
        &self,
        workspace_id: &WorkspaceId,
        cursor: Option<EventCursor>,
        limit: NonZeroUsize,
    ) -> Result<Vec<WorkspaceEvent>, WorkspaceEventStoreError> {
        self.read(workspace_id, |state| {
            state
                .events
                .iter()
                .filter(|event| cursor.is_none_or(|cursor| event.cursor > cursor))
                .take(limit.get())
                .cloned()
                .collect()
        })
    }

    fn checkpoint(
        &self,
        workspace_id: &WorkspaceId,
        subscriber_id: &SubscriberId,
    ) -> Result<Option<SubscriberCheckpoint>, WorkspaceEventStoreError> {
        self.read(workspace_id, |state| {
            state
                .checkpoints
                .iter()
                .find(|checkpoint| &checkpoint.subscriber_id == subscriber_id)
                .cloned()
        })
    }

    fn checkpoints(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Vec<SubscriberCheckpoint>, WorkspaceEventStoreError> {
        self.read(workspace_id, |state| state.checkpoints.clone())
    }

    fn compare_and_set_checkpoint(
        &self,
        workspace_id: &WorkspaceId,
        expected: Option<&SubscriberCheckpoint>,
        replacement: Option<&SubscriberCheckpoint>,
    ) -> Result<(), WorkspaceEventStoreError> {
        let subscriber_id =
            super::memory::checkpoint_subscriber(workspace_id, expected, replacement)?;
        self.mutate(workspace_id, |state| {
            super::memory::update_checkpoint(
                &mut state.checkpoints,
                &subscriber_id,
                expected,
                replacement,
            )
        })
    }

    fn apply_retention(
        &self,
        workspace_id: &WorkspaceId,
        plan: &RetentionPlan,
    ) -> Result<RetentionReport, WorkspaceEventStoreError> {
        self.mutate(workspace_id, |state| {
            if state.head != plan.expected_head
                || plan
                    .retain_from
                    .zip(state.head)
                    .is_some_and(|(retain_from, head)| retain_from > head)
            {
                return Err(WorkspaceEventStoreError::Conflict);
            }
            let events_before = state.events.len();
            if let Some(retain_from) = plan.retain_from {
                state.events.retain(|event| event.cursor >= retain_from);
            }
            let checkpoints_before = state.checkpoints.len();
            state
                .checkpoints
                .retain(|checkpoint| !plan.remove_subscribers.contains(&checkpoint.subscriber_id));
            state.oldest = state.events.first().map(|event| event.cursor);
            Ok(RetentionReport {
                retained_events: state.events.len() as u64,
                removed_events: (events_before - state.events.len()) as u64,
                retained_subscribers: state.checkpoints.len() as u64,
                removed_subscribers: (checkpoints_before - state.checkpoints.len()) as u64,
                oldest_available_cursor: state.oldest,
                head_cursor: state.head,
            })
        })
    }
}

fn workspace_key(workspace_id: &WorkspaceId) -> Result<Vec<u8>, WorkspaceEventStoreError> {
    let encoded =
        serde_json::to_vec(workspace_id).map_err(|_| WorkspaceEventStoreError::WriteFailed)?;
    let mut key = Vec::with_capacity(encoded.len() + 1);
    key.push(WORKSPACE_TAG);
    key.extend_from_slice(&encoded);
    Ok(key)
}

fn decode_workspace_key(key: &[u8]) -> Result<WorkspaceId, WorkspaceEventStoreError> {
    let (&tag, encoded) = key
        .split_first()
        .ok_or(WorkspaceEventStoreError::CorruptData)?;
    if tag != WORKSPACE_TAG {
        return Err(WorkspaceEventStoreError::CorruptData);
    }
    let workspace_id: WorkspaceId =
        serde_json::from_slice(encoded).map_err(|_| WorkspaceEventStoreError::CorruptData)?;
    if workspace_key(&workspace_id).map_err(|_| WorkspaceEventStoreError::CorruptData)? != key {
        return Err(WorkspaceEventStoreError::CorruptData);
    }
    Ok(workspace_id)
}

fn decode_state(
    workspace_id: &WorkspaceId,
    value: &[u8],
) -> Result<PersistedWorkspaceState, WorkspaceEventStoreError> {
    let state: PersistedWorkspaceState =
        serde_json::from_slice(value).map_err(|_| WorkspaceEventStoreError::CorruptData)?;
    validate_state(workspace_id, &state)?;
    let canonical =
        serde_json::to_vec(&state).map_err(|_| WorkspaceEventStoreError::CorruptData)?;
    if canonical != value {
        return Err(WorkspaceEventStoreError::CorruptData);
    }
    Ok(state)
}

fn canonicalize(state: &mut PersistedWorkspaceState) {
    state.events.sort_by_key(|event| event.cursor);
    super::memory::sort_checkpoints(&mut state.checkpoints);
    state
        .latest_paths
        .sort_by(|left, right| left.path.cmp(&right.path));
}

fn validate_state(
    workspace_id: &WorkspaceId,
    state: &PersistedWorkspaceState,
) -> Result<(), WorkspaceEventStoreError> {
    let mut latest_retained = std::collections::HashMap::new();
    for event in &state.events {
        latest_retained.insert(&event.path, event);
        super::memory::validate_metadata(&event.path, event.kind, event.version)?;
    }
    for latest in &state.latest_paths {
        super::memory::validate_metadata(&latest.path, latest.kind, latest.version)?;
        if let Some(event) = latest_retained.remove(&latest.path) {
            if latest.cursor != event.cursor
                || latest.kind != event.kind
                || latest.version != event.version
            {
                return Err(WorkspaceEventStoreError::CorruptData);
            }
        } else if Some(latest.cursor) >= state.oldest {
            // Only a pruned event can lack a matching retained record.
            return Err(WorkspaceEventStoreError::CorruptData);
        }
        if Some(latest.cursor) > state.head {
            return Err(WorkspaceEventStoreError::CorruptData);
        }
    }
    if !latest_retained.is_empty()
        || state
            .events
            .iter()
            .any(|event| &event.workspace_id != workspace_id)
        || state.checkpoints.iter().any(|checkpoint| {
            &checkpoint.workspace_id != workspace_id
                || checkpoint.delivered_cursor > state.head
                || checkpoint.acknowledged_cursor > checkpoint.delivered_cursor
        })
        || state
            .events
            .windows(2)
            .any(|pair| pair[0].cursor.checked_next() != Ok(pair[1].cursor))
        || state
            .checkpoints
            .windows(2)
            .any(|pair| pair[0].subscriber_id == pair[1].subscriber_id)
        || state
            .latest_paths
            .windows(2)
            .any(|pair| pair[0].path >= pair[1].path)
        || state.events.first().map(|event| event.cursor) != state.oldest
        || state.events.last().map(|event| event.cursor) != state.head
    {
        return Err(WorkspaceEventStoreError::CorruptData);
    }
    Ok(())
}
