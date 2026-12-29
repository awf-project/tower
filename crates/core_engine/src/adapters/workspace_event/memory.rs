use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroUsize;
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::domain::{
    EventCursor, RelativePath, SubscriberCheckpoint, SubscriberId, Timestamp, WorkspaceEvent,
    WorkspaceId,
};
use crate::ports::{
    LatestPathState, RetentionPlan, RetentionReport, WorkspaceEventClockPort,
    WorkspaceEventStoreError, WorkspaceEventStorePort,
};

#[derive(Clone, Debug, Default)]
struct WorkspaceState {
    events: BTreeMap<EventCursor, WorkspaceEvent>,
    checkpoints: Vec<SubscriberCheckpoint>,
    latest_paths: BTreeMap<RelativePath, LatestPathState>,
    head: Option<EventCursor>,
    oldest: Option<EventCursor>,
}

#[derive(Debug, Default)]
pub struct InMemoryWorkspaceEventStore {
    workspaces: RwLock<HashMap<WorkspaceId, WorkspaceState>>,
    #[cfg(feature = "testing")]
    read_gate: Option<super::ReadCriticalSectionGate>,
}

impl InMemoryWorkspaceEventStore {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(feature = "testing")]
    pub fn with_read_critical_section_gate(gate: super::ReadCriticalSectionGate) -> Self {
        Self {
            workspaces: RwLock::new(HashMap::new()),
            read_gate: Some(gate),
        }
    }

    fn read<T>(
        &self,
        workspace_id: &WorkspaceId,
        read: impl FnOnce(Option<&WorkspaceState>) -> T,
    ) -> Result<T, WorkspaceEventStoreError> {
        let value = {
            let workspaces = self
                .workspaces
                .read()
                .map_err(|_| WorkspaceEventStoreError::ReadFailed)?;
            read(workspaces.get(workspace_id))
        };
        #[cfg(feature = "testing")]
        if let Some(gate) = &self.read_gate {
            gate.enter_and_wait();
        }
        Ok(value)
    }
}

impl crate::ports::workspace_event::CheckpointAdmission for InMemoryWorkspaceEventStore {
    fn commit_admission(
        &self,
        expected: &[SubscriberCheckpoint],
        remove: &[SubscriberId],
        newcomer: &SubscriberCheckpoint,
    ) -> Result<(), WorkspaceEventStoreError> {
        let mut workspaces = self
            .workspaces
            .write()
            .map_err(|_| WorkspaceEventStoreError::WriteFailed)?;
        let state = workspaces.entry(newcomer.workspace_id.clone()).or_default();
        if newcomer.delivered_cursor > state.head {
            return Err(WorkspaceEventStoreError::CorruptData);
        }
        admit(&mut state.checkpoints, expected, remove, newcomer)
    }
}

pub(super) fn admit(
    checkpoints: &mut Vec<SubscriberCheckpoint>,
    expected: &[SubscriberCheckpoint],
    remove: &[SubscriberId],
    newcomer: &SubscriberCheckpoint,
) -> Result<(), WorkspaceEventStoreError> {
    if newcomer.acknowledged_cursor > newcomer.delivered_cursor {
        return Err(WorkspaceEventStoreError::CorruptData);
    }
    if checkpoints != expected
        || checkpoints
            .iter()
            .any(|current| current.subscriber_id == newcomer.subscriber_id)
    {
        return Err(WorkspaceEventStoreError::Conflict);
    }
    checkpoints.retain(|current| !remove.contains(&current.subscriber_id));
    checkpoints.push(newcomer.clone());
    sort_checkpoints(checkpoints);
    Ok(())
}

impl WorkspaceEventStorePort for InMemoryWorkspaceEventStore {
    fn head_cursor(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Option<EventCursor>, WorkspaceEventStoreError> {
        self.read(workspace_id, |state| state.and_then(|state| state.head))
    }

    fn oldest_available_cursor(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Option<EventCursor>, WorkspaceEventStoreError> {
        self.read(workspace_id, |state| state.and_then(|state| state.oldest))
    }

    fn latest_path_state(
        &self,
        workspace_id: &WorkspaceId,
        path: &RelativePath,
    ) -> Result<Option<LatestPathState>, WorkspaceEventStoreError> {
        self.read(workspace_id, |state| {
            state.and_then(|state| state.latest_paths.get(path).cloned())
        })
    }

    fn append_event(
        &self,
        workspace_id: &WorkspaceId,
        expected_head: Option<EventCursor>,
        event: &WorkspaceEvent,
        latest_path_state: &LatestPathState,
    ) -> Result<(), WorkspaceEventStoreError> {
        validate_append(workspace_id, expected_head, event, latest_path_state)?;

        let mut workspaces = self
            .workspaces
            .write()
            .map_err(|_| WorkspaceEventStoreError::WriteFailed)?;
        let state = workspaces.entry(workspace_id.clone()).or_default();
        if state.head != expected_head {
            return Err(WorkspaceEventStoreError::Conflict);
        }
        state.events.insert(event.cursor, event.clone());
        state.head = Some(event.cursor);
        state.oldest.get_or_insert(event.cursor);
        state
            .latest_paths
            .insert(event.path.clone(), latest_path_state.clone());
        Ok(())
    }

    fn replay_events(
        &self,
        workspace_id: &WorkspaceId,
        cursor: Option<EventCursor>,
        limit: NonZeroUsize,
    ) -> Result<Vec<WorkspaceEvent>, WorkspaceEventStoreError> {
        self.read(workspace_id, |state| {
            state
                .into_iter()
                .flat_map(|state| state.events.values())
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
            state.and_then(|state| {
                state
                    .checkpoints
                    .iter()
                    .find(|checkpoint| &checkpoint.subscriber_id == subscriber_id)
                    .cloned()
            })
        })
    }

    fn checkpoints(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Vec<SubscriberCheckpoint>, WorkspaceEventStoreError> {
        self.read(workspace_id, |state| {
            state
                .map(|state| state.checkpoints.clone())
                .unwrap_or_default()
        })
    }

    fn compare_and_set_checkpoint(
        &self,
        workspace_id: &WorkspaceId,
        expected: Option<&SubscriberCheckpoint>,
        replacement: Option<&SubscriberCheckpoint>,
    ) -> Result<(), WorkspaceEventStoreError> {
        let subscriber_id = checkpoint_subscriber(workspace_id, expected, replacement)?;
        let mut workspaces = self
            .workspaces
            .write()
            .map_err(|_| WorkspaceEventStoreError::WriteFailed)?;
        let state = workspaces.entry(workspace_id.clone()).or_default();
        if replacement.is_some_and(|checkpoint| checkpoint.delivered_cursor > state.head) {
            return Err(WorkspaceEventStoreError::CorruptData);
        }
        update_checkpoint(
            &mut state.checkpoints,
            &subscriber_id,
            expected,
            replacement,
        )?;
        sort_checkpoints(&mut state.checkpoints);
        Ok(())
    }

    fn apply_retention(
        &self,
        workspace_id: &WorkspaceId,
        plan: &RetentionPlan,
    ) -> Result<RetentionReport, WorkspaceEventStoreError> {
        let mut workspaces = self
            .workspaces
            .write()
            .map_err(|_| WorkspaceEventStoreError::WriteFailed)?;
        let state = workspaces.entry(workspace_id.clone()).or_default();
        apply_retention(state, plan)
    }
}

pub(super) fn validate_metadata(
    path: &RelativePath,
    kind: crate::domain::EventKind,
    version: Option<crate::domain::ContentHash>,
) -> Result<(), WorkspaceEventStoreError> {
    crate::domain::WorkspaceEventDraft::new(
        kind,
        path.clone(),
        version,
        Timestamp(0),
        crate::domain::EventOrigin::StartupReconciliation,
    )
    .map(|_| ())
    .map_err(|_| WorkspaceEventStoreError::CorruptData)
}

pub(super) fn validate_append(
    workspace_id: &WorkspaceId,
    expected_head: Option<EventCursor>,
    event: &WorkspaceEvent,
    latest_path_state: &LatestPathState,
) -> Result<(), WorkspaceEventStoreError> {
    validate_metadata(&event.path, event.kind, event.version)?;
    if event.id != crate::domain::EventId::derive(workspace_id, event.cursor) {
        return Err(WorkspaceEventStoreError::CorruptData);
    }
    if &event.workspace_id != workspace_id
        || latest_path_state.cursor != event.cursor
        || latest_path_state.kind != event.kind
        || latest_path_state.version != event.version
    {
        return Err(WorkspaceEventStoreError::Conflict);
    }
    let expected_cursor = match expected_head {
        Some(cursor) => cursor
            .checked_next()
            .map_err(|_| WorkspaceEventStoreError::Conflict)?,
        None => EventCursor::new(1).map_err(|_| WorkspaceEventStoreError::Conflict)?,
    };
    if event.cursor != expected_cursor {
        return Err(WorkspaceEventStoreError::Conflict);
    }
    Ok(())
}

pub(super) fn update_checkpoint(
    checkpoints: &mut Vec<SubscriberCheckpoint>,
    subscriber_id: &SubscriberId,
    expected: Option<&SubscriberCheckpoint>,
    replacement: Option<&SubscriberCheckpoint>,
) -> Result<(), WorkspaceEventStoreError> {
    if replacement
        .is_some_and(|checkpoint| checkpoint.acknowledged_cursor > checkpoint.delivered_cursor)
    {
        return Err(WorkspaceEventStoreError::CorruptData);
    }
    let position = checkpoints
        .iter()
        .position(|checkpoint| &checkpoint.subscriber_id == subscriber_id);
    let current = position.map(|position| &checkpoints[position]);
    if current != expected {
        return Err(WorkspaceEventStoreError::Conflict);
    }
    match (position, replacement) {
        (Some(position), Some(replacement)) => checkpoints[position] = replacement.clone(),
        (Some(position), None) => {
            checkpoints.remove(position);
        }
        (None, Some(replacement)) => checkpoints.push(replacement.clone()),
        (None, None) => {}
    }
    Ok(())
}

pub(super) fn checkpoint_subscriber(
    workspace_id: &WorkspaceId,
    expected: Option<&SubscriberCheckpoint>,
    replacement: Option<&SubscriberCheckpoint>,
) -> Result<SubscriberId, WorkspaceEventStoreError> {
    let checkpoint = replacement
        .or(expected)
        .ok_or(WorkspaceEventStoreError::Conflict)?;
    if &checkpoint.workspace_id != workspace_id
        || expected.is_some_and(|expected| {
            &expected.workspace_id != workspace_id
                || expected.subscriber_id != checkpoint.subscriber_id
        })
    {
        return Err(WorkspaceEventStoreError::Conflict);
    }
    Ok(checkpoint.subscriber_id.clone())
}

pub(super) fn sort_checkpoints(checkpoints: &mut [SubscriberCheckpoint]) {
    checkpoints.sort_by(|left, right| left.subscriber_id.cmp(&right.subscriber_id));
}

fn apply_retention(
    state: &mut WorkspaceState,
    plan: &RetentionPlan,
) -> Result<RetentionReport, WorkspaceEventStoreError> {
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
        state.events.retain(|cursor, _| *cursor >= retain_from);
    }
    let checkpoints_before = state.checkpoints.len();
    state
        .checkpoints
        .retain(|checkpoint| !plan.remove_subscribers.contains(&checkpoint.subscriber_id));
    state.oldest = state.events.keys().next().copied();

    Ok(RetentionReport {
        retained_events: state.events.len() as u64,
        removed_events: (events_before - state.events.len()) as u64,
        retained_subscribers: state.checkpoints.len() as u64,
        removed_subscribers: (checkpoints_before - state.checkpoints.len()) as u64,
        oldest_available_cursor: state.oldest,
        head_cursor: state.head,
    })
}

#[derive(Debug, Default)]
pub struct SystemClock;

impl SystemClock {
    pub fn new() -> Self {
        Self
    }
}

impl WorkspaceEventClockPort for SystemClock {
    fn now_utc(&self) -> Timestamp {
        Timestamp(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        )
    }
}
