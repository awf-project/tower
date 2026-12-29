use std::num::NonZeroUsize;

use thiserror::Error;

use crate::domain::{
    ContentHash, EventCursor, EventKind, RelativePath, ReplayOutcome, SubscriberCheckpoint,
    SubscriberId, Timestamp, WorkspaceEvent, WorkspaceEventDraft, WorkspaceEventError, WorkspaceId,
};

pub use super::workspace_event_service::WorkspaceEventService;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct LatestPathState {
    pub kind: EventKind,
    pub version: Option<ContentHash>,
    pub cursor: EventCursor,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RetentionPlan {
    pub expected_head: Option<EventCursor>,
    pub retain_from: Option<EventCursor>,
    pub remove_subscribers: Vec<SubscriberId>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RetentionReport {
    pub retained_events: u64,
    pub removed_events: u64,
    pub retained_subscribers: u64,
    pub removed_subscribers: u64,
    pub oldest_available_cursor: Option<EventCursor>,
    pub head_cursor: Option<EventCursor>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Error)]
pub enum WorkspaceEventStoreError {
    #[error("Conflict")]
    Conflict,
    #[error("CorruptData")]
    CorruptData,
    #[error("ReadFailed")]
    ReadFailed,
    #[error("WriteFailed")]
    WriteFailed,
    #[error("DurabilityUncertain")]
    DurabilityUncertain,
}

#[derive(Clone, PartialEq, Eq, Debug, Error)]
pub enum WorkspaceEventServiceError {
    #[error("Domain({0})")]
    Domain(WorkspaceEventError),
    #[error("InvalidReplayLimit")]
    InvalidReplayLimit,
    #[error("CursorBeyondHead")]
    CursorBeyondHead {
        requested: EventCursor,
        head: Option<EventCursor>,
    },
    #[error("AcknowledgementBeyondDelivered")]
    AcknowledgementBeyondDelivered {
        requested: EventCursor,
        delivered: Option<EventCursor>,
    },
    #[error("Store({0})")]
    Store(WorkspaceEventStoreError),
}

pub trait WorkspaceEventUseCase {
    fn record(
        &self,
        workspace_id: &WorkspaceId,
        draft: WorkspaceEventDraft,
    ) -> Result<Option<WorkspaceEvent>, WorkspaceEventServiceError>;

    fn register_subscriber(
        &self,
        workspace_id: &WorkspaceId,
        subscriber_id: SubscriberId,
        cursor: Option<EventCursor>,
    ) -> Result<SubscriberCheckpoint, WorkspaceEventServiceError>;

    fn replay(
        &self,
        workspace_id: &WorkspaceId,
        subscriber_id: &SubscriberId,
        cursor: Option<EventCursor>,
        limit: usize,
    ) -> Result<ReplayOutcome, WorkspaceEventServiceError>;

    fn replay_from_recovery(
        &self,
        workspace_id: &WorkspaceId,
        subscriber_id: &SubscriberId,
        cursor: Option<EventCursor>,
        limit: usize,
    ) -> Result<ReplayOutcome, WorkspaceEventServiceError>;

    fn acknowledge(
        &self,
        workspace_id: &WorkspaceId,
        subscriber_id: &SubscriberId,
        cursor: EventCursor,
    ) -> Result<SubscriberCheckpoint, WorkspaceEventServiceError>;

    fn run_retention(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<RetentionReport, WorkspaceEventServiceError>;
}

/// Optional optimization for stores that support multi-checkpoint transactions.
/// Commit a new subscriber and its planned removals as one checkpoint CAS.
/// A single-checkpoint CAS cannot protect the capacity decision against
/// concurrent admissions or a victim whose activity changed during planning.
pub trait CheckpointAdmission {
    fn commit_admission(
        &self,
        expected: &[SubscriberCheckpoint],
        remove: &[SubscriberId],
        newcomer: &SubscriberCheckpoint,
    ) -> Result<(), WorkspaceEventStoreError>;
}

pub trait WorkspaceEventStorePort {
    fn head_cursor(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Option<EventCursor>, WorkspaceEventStoreError>;

    fn oldest_available_cursor(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Option<EventCursor>, WorkspaceEventStoreError>;

    fn latest_path_state(
        &self,
        workspace_id: &WorkspaceId,
        path: &RelativePath,
    ) -> Result<Option<LatestPathState>, WorkspaceEventStoreError>;

    fn append_event(
        &self,
        workspace_id: &WorkspaceId,
        expected_head: Option<EventCursor>,
        event: &WorkspaceEvent,
        latest_path_state: &LatestPathState,
    ) -> Result<(), WorkspaceEventStoreError>;

    fn replay_events(
        &self,
        workspace_id: &WorkspaceId,
        cursor: Option<EventCursor>,
        limit: NonZeroUsize,
    ) -> Result<Vec<WorkspaceEvent>, WorkspaceEventStoreError>;

    fn checkpoint(
        &self,
        workspace_id: &WorkspaceId,
        subscriber_id: &SubscriberId,
    ) -> Result<Option<SubscriberCheckpoint>, WorkspaceEventStoreError>;

    fn checkpoints(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Vec<SubscriberCheckpoint>, WorkspaceEventStoreError>;

    fn compare_and_set_checkpoint(
        &self,
        workspace_id: &WorkspaceId,
        expected: Option<&SubscriberCheckpoint>,
        replacement: Option<&SubscriberCheckpoint>,
    ) -> Result<(), WorkspaceEventStoreError>;

    fn apply_retention(
        &self,
        workspace_id: &WorkspaceId,
        plan: &RetentionPlan,
    ) -> Result<RetentionReport, WorkspaceEventStoreError>;
}

pub trait WorkspaceEventClockPort {
    fn now_utc(&self) -> Timestamp;
}
