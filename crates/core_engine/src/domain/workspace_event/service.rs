use std::{cmp::max, num::NonZeroUsize, sync::Arc};

use crate::domain::{
    EventCursor, EventId, EventKind, HistoryGap, HistoryGapKind, ReplayOutcome, ReplayPage,
    RetentionPolicy, SubscriberCheckpoint, SubscriberId, WorkspaceEvent, WorkspaceEventDraft,
    WorkspaceId,
};
use crate::ports::workspace_event::{
    CheckpointAdmission, LatestPathState, RetentionPlan, RetentionReport, WorkspaceEventClockPort,
    WorkspaceEventServiceError, WorkspaceEventStoreError, WorkspaceEventStorePort,
    WorkspaceEventUseCase,
};

const MAX_CAS_ATTEMPTS: usize = 4;

pub struct WorkspaceEventService {
    admission: Option<Arc<dyn CheckpointAdmission + Send + Sync>>,
    membership: std::sync::Mutex<()>,
    store: Arc<dyn WorkspaceEventStorePort + Send + Sync>,
    clock: Arc<dyn WorkspaceEventClockPort + Send + Sync>,
    retention_policy: RetentionPolicy,
}

struct ReplayRequest {
    requested_after: Option<EventCursor>,
    store_after: Option<EventCursor>,
    limit: NonZeroUsize,
    head: Option<EventCursor>,
}

impl WorkspaceEventService {
    pub fn new(
        store: Arc<dyn WorkspaceEventStorePort + Send + Sync>,
        clock: Arc<dyn WorkspaceEventClockPort + Send + Sync>,
        retention_policy: RetentionPolicy,
    ) -> Self {
        Self {
            membership: std::sync::Mutex::new(()),
            admission: None,
            store,
            clock,
            retention_policy,
        }
    }

    /// Keep admission and eviction in one durable transaction when supported.
    pub fn with_atomic_admission<
        S: WorkspaceEventStorePort + CheckpointAdmission + Send + Sync + 'static,
    >(
        store: Arc<S>,
        clock: Arc<dyn WorkspaceEventClockPort + Send + Sync>,
        policy: RetentionPolicy,
    ) -> Self {
        let mut service = Self::new(store.clone(), clock, policy);
        service.admission = Some(store);
        service
    }

    fn admit(
        &self,
        head: Option<EventCursor>,
        checkpoints: &[SubscriberCheckpoint],
        replacement: &SubscriberCheckpoint,
    ) -> Result<(), WorkspaceEventStoreError> {
        let workspace = &replacement.workspace_id;
        let capacity = self.retention_policy.subscribers.get() as usize;
        let remove =
            self.subscriber_removals(checkpoints, replacement.last_activity.0, capacity - 1);
        if let Some(admission) = &self.admission {
            return admission.commit_admission(checkpoints, &remove, replacement);
        }
        // The base port only supports single-checkpoint CAS. Insert first so a
        // rejected registration cannot evict an existing subscriber.
        self.store
            .compare_and_set_checkpoint(workspace, None, Some(replacement))?;
        if remove.is_empty() {
            return Ok(());
        }
        let plan = RetentionPlan {
            expected_head: head,
            retain_from: None,
            remove_subscribers: remove,
        };
        if let Err(error) = self.store.apply_retention(workspace, &plan) {
            if error != WorkspaceEventStoreError::DurabilityUncertain {
                self.store
                    .compare_and_set_checkpoint(workspace, Some(replacement), None)
                    .map_err(|_| WorkspaceEventStoreError::DurabilityUncertain)?;
            }
            return Err(error);
        }
        Ok(())
    }

    fn store<T>(
        result: Result<T, WorkspaceEventStoreError>,
    ) -> Result<T, WorkspaceEventServiceError> {
        result.map_err(WorkspaceEventServiceError::Store)
    }

    fn gap(
        kind: HistoryGapKind,
        requested_after: Option<EventCursor>,
        oldest_available: Option<EventCursor>,
    ) -> ReplayOutcome {
        ReplayOutcome::Gap(HistoryGap {
            kind,
            requested_after,
            oldest_available,
            recovery_cursor: oldest_available,
        })
    }

    fn validate_cursor(
        cursor: Option<EventCursor>,
        head: Option<EventCursor>,
    ) -> Result<(), WorkspaceEventServiceError> {
        if let Some(requested) = cursor
            && head.is_none_or(|head| requested > head)
        {
            return Err(WorkspaceEventServiceError::CursorBeyondHead { requested, head });
        }
        Ok(())
    }

    fn history_pruned(cursor: Option<EventCursor>, oldest: Option<EventCursor>) -> bool {
        match (cursor, oldest) {
            (_, None) => false,
            (Some(cursor), Some(oldest)) => cursor < oldest,
            (None, Some(oldest)) => oldest.get() > 1,
        }
    }

    fn expired(&self, checkpoint: &SubscriberCheckpoint, now: u64) -> bool {
        now.saturating_sub(checkpoint.last_activity.0)
            > u64::from(self.retention_policy.inactivity_seconds.get())
    }

    fn subscriber_removals(
        &self,
        checkpoints: &[SubscriberCheckpoint],
        now: u64,
        capacity: usize,
    ) -> Vec<SubscriberId> {
        let mut expired = Vec::new();
        let mut active = Vec::new();
        for checkpoint in checkpoints {
            let id = &checkpoint.subscriber_id;
            let name = id.as_str();
            let activity = checkpoint.last_activity.0;
            if self.expired(checkpoint, now) {
                expired.push((name, id));
            } else {
                active.push((activity, name, id));
            }
        }
        expired.sort_by_key(|(name, _)| *name);
        active.sort_by_key(|(activity, name, _)| (*activity, *name));
        let excess = active.len().saturating_sub(capacity);
        expired
            .into_iter()
            .map(|(_, id)| id)
            .chain(active.into_iter().take(excess).map(|(_, _, id)| id))
            .cloned()
            .collect()
    }

    fn replay_inner(
        &self,
        workspace_id: &WorkspaceId,
        subscriber_id: &SubscriberId,
        cursor: Option<EventCursor>,
        limit: usize,
        from_recovery: bool,
    ) -> Result<ReplayOutcome, WorkspaceEventServiceError> {
        let limit =
            NonZeroUsize::new(limit).ok_or(WorkspaceEventServiceError::InvalidReplayLimit)?;

        for _ in 0..MAX_CAS_ATTEMPTS {
            let oldest = Self::store(self.store.oldest_available_cursor(workspace_id))?;
            let checkpoint = Self::store(self.store.checkpoint(workspace_id, subscriber_id))?;
            let Some(checkpoint) = checkpoint else {
                return Ok(Self::gap(
                    HistoryGapKind::SubscriberStateMissing,
                    cursor,
                    oldest,
                ));
            };
            let head = Self::store(self.store.head_cursor(workspace_id))?;
            Self::validate_cursor(cursor, head)?;
            if self.expired(&checkpoint, self.clock.now_utc().0) {
                return Ok(Self::gap(
                    HistoryGapKind::SubscriberStateMissing,
                    cursor,
                    oldest,
                ));
            }

            if Self::history_pruned(cursor, oldest) {
                return Ok(Self::gap(HistoryGapKind::HistoryPruned, cursor, oldest));
            }

            let store_after = if from_recovery && let Some(cursor) = cursor {
                let value = cursor.get();
                if value > 1 {
                    Some(EventCursor::new(value - 1).map_err(WorkspaceEventServiceError::Domain)?)
                } else {
                    None
                }
            } else {
                cursor
            };
            let request = ReplayRequest {
                requested_after: cursor,
                store_after,
                limit,
                head,
            };
            match self.replay_page(workspace_id, request, &checkpoint) {
                Err(WorkspaceEventServiceError::Store(WorkspaceEventStoreError::Conflict)) => {}
                result => return result,
            }
        }

        Err(WorkspaceEventServiceError::Store(
            WorkspaceEventStoreError::Conflict,
        ))
    }

    fn replay_page(
        &self,
        workspace_id: &WorkspaceId,
        request: ReplayRequest,
        checkpoint: &SubscriberCheckpoint,
    ) -> Result<ReplayOutcome, WorkspaceEventServiceError> {
        let events = Self::store(self.store.replay_events(
            workspace_id,
            request.store_after,
            request.limit,
        ))?;
        // Retention can advance between the initial boundary check and the page read.
        let current_oldest = Self::store(self.store.oldest_available_cursor(workspace_id))?;
        if Self::history_pruned(request.requested_after, current_oldest) {
            return Ok(Self::gap(
                HistoryGapKind::HistoryPruned,
                request.requested_after,
                current_oldest,
            ));
        }
        let delivered = events.last().map(|event| event.cursor);
        let next_cursor = delivered.or(request.requested_after);
        let has_more = next_cursor
            .zip(request.head)
            .is_some_and(|(next_cursor, head)| next_cursor < head);

        if let Some(delivered) = delivered {
            let mut replacement = checkpoint.clone();
            replacement.delivered_cursor = Some(
                replacement
                    .delivered_cursor
                    .map_or(delivered, |current| max(current, delivered)),
            );
            replacement.last_activity = self.clock.now_utc();

            Self::store(self.store.compare_and_set_checkpoint(
                workspace_id,
                Some(checkpoint),
                Some(&replacement),
            ))?;
        }

        Ok(ReplayOutcome::Page(ReplayPage {
            events,
            requested_after: request.requested_after,
            next_cursor,
            has_more,
        }))
    }
}

impl WorkspaceEventUseCase for WorkspaceEventService {
    fn record(
        &self,
        workspace_id: &WorkspaceId,
        draft: WorkspaceEventDraft,
    ) -> Result<Option<WorkspaceEvent>, WorkspaceEventServiceError> {
        let draft = WorkspaceEventDraft::new(
            draft.kind,
            draft.path,
            draft.version,
            draft.timestamp,
            draft.origin,
        )
        .map_err(WorkspaceEventServiceError::Domain)?;

        for _ in 0..MAX_CAS_ATTEMPTS {
            let head = Self::store(self.store.head_cursor(workspace_id))?;
            let latest = Self::store(self.store.latest_path_state(workspace_id, &draft.path))?;

            if latest
                .as_ref()
                .is_some_and(|latest| match (latest.kind, draft.kind) {
                    (EventKind::Deleted, EventKind::Deleted) => true,
                    (EventKind::Deleted, _) | (_, EventKind::Deleted) => false,
                    _ => latest.version.is_some() && latest.version == draft.version,
                })
            {
                return Ok(None);
            }

            let cursor = match head {
                Some(cursor) => cursor
                    .checked_next()
                    .map_err(WorkspaceEventServiceError::Domain)?,
                None => EventCursor::new(1).map_err(WorkspaceEventServiceError::Domain)?,
            };
            let event = WorkspaceEvent {
                workspace_id: workspace_id.clone(),
                id: EventId::derive(workspace_id, cursor),
                cursor,
                kind: draft.kind,
                path: draft.path.clone(),
                version: draft.version,
                timestamp: draft.timestamp,
                origin: draft.origin,
            };
            let latest = LatestPathState {
                kind: event.kind,
                version: event.version,
                cursor,
            };

            match self.store.append_event(workspace_id, head, &event, &latest) {
                Ok(()) => return Ok(Some(event)),
                Err(WorkspaceEventStoreError::Conflict) => {}
                Err(error) => return Err(WorkspaceEventServiceError::Store(error)),
            }
        }

        Err(WorkspaceEventServiceError::Store(
            WorkspaceEventStoreError::Conflict,
        ))
    }

    fn register_subscriber(
        &self,
        workspace_id: &WorkspaceId,
        subscriber_id: SubscriberId,
        cursor: Option<EventCursor>,
    ) -> Result<SubscriberCheckpoint, WorkspaceEventServiceError> {
        let _membership = self
            .membership
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for _ in 0..MAX_CAS_ATTEMPTS {
            let current = Self::store(self.store.checkpoint(workspace_id, &subscriber_id))?;
            let head = Self::store(self.store.head_cursor(workspace_id))?;
            Self::validate_cursor(cursor, head)?;
            let replacement = SubscriberCheckpoint {
                workspace_id: workspace_id.clone(),
                subscriber_id: subscriber_id.clone(),
                delivered_cursor: cursor,
                acknowledged_cursor: cursor,
                last_activity: self.clock.now_utc(),
            };

            let result = if let Some(current) = current.as_ref() {
                self.store.compare_and_set_checkpoint(
                    workspace_id,
                    Some(current),
                    Some(&replacement),
                )
            } else {
                let checkpoints = Self::store(self.store.checkpoints(workspace_id))?;
                self.admit(head, &checkpoints, &replacement)
            };
            match result {
                Ok(()) => return Ok(replacement),
                Err(WorkspaceEventStoreError::Conflict) => {}
                Err(error) => return Err(WorkspaceEventServiceError::Store(error)),
            }
        }

        Err(WorkspaceEventServiceError::Store(
            WorkspaceEventStoreError::Conflict,
        ))
    }

    fn replay(
        &self,
        workspace_id: &WorkspaceId,
        subscriber_id: &SubscriberId,
        cursor: Option<EventCursor>,
        limit: usize,
    ) -> Result<ReplayOutcome, WorkspaceEventServiceError> {
        self.replay_inner(workspace_id, subscriber_id, cursor, limit, false)
    }

    fn replay_from_recovery(
        &self,
        workspace_id: &WorkspaceId,
        subscriber_id: &SubscriberId,
        cursor: Option<EventCursor>,
        limit: usize,
    ) -> Result<ReplayOutcome, WorkspaceEventServiceError> {
        self.replay_inner(workspace_id, subscriber_id, cursor, limit, true)
    }

    fn acknowledge(
        &self,
        workspace_id: &WorkspaceId,
        subscriber_id: &SubscriberId,
        cursor: EventCursor,
    ) -> Result<SubscriberCheckpoint, WorkspaceEventServiceError> {
        for _ in 0..MAX_CAS_ATTEMPTS {
            let current = Self::store(self.store.checkpoint(workspace_id, subscriber_id))?;
            let Some(current) = current else {
                return Err(WorkspaceEventServiceError::AcknowledgementBeyondDelivered {
                    requested: cursor,
                    delivered: None,
                });
            };
            if current
                .delivered_cursor
                .is_none_or(|delivered| cursor > delivered)
            {
                return Err(WorkspaceEventServiceError::AcknowledgementBeyondDelivered {
                    requested: cursor,
                    delivered: current.delivered_cursor,
                });
            }
            if current
                .acknowledged_cursor
                .is_some_and(|acknowledged| cursor <= acknowledged)
            {
                return Ok(current);
            }

            let mut replacement = current.clone();
            replacement.acknowledged_cursor = Some(cursor);
            replacement.last_activity = self.clock.now_utc();
            match self.store.compare_and_set_checkpoint(
                workspace_id,
                Some(&current),
                Some(&replacement),
            ) {
                Ok(()) => return Ok(replacement),
                Err(WorkspaceEventStoreError::Conflict) => {}
                Err(error) => return Err(WorkspaceEventServiceError::Store(error)),
            }
        }

        Err(WorkspaceEventServiceError::Store(
            WorkspaceEventStoreError::Conflict,
        ))
    }

    fn run_retention(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<RetentionReport, WorkspaceEventServiceError> {
        let _membership = self
            .membership
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for _ in 0..MAX_CAS_ATTEMPTS {
            let head = Self::store(self.store.head_cursor(workspace_id))?;
            let checkpoints = Self::store(self.store.checkpoints(workspace_id))?;
            let remove_subscribers = self.subscriber_removals(
                &checkpoints,
                self.clock.now_utc().0,
                self.retention_policy.subscribers.get() as usize,
            );

            let retain_from = head
                .map(|head| {
                    let retained = u64::from(self.retention_policy.retained_events.get());
                    let first = head.get().saturating_sub(retained - 1).max(1);
                    EventCursor::new(first).map_err(WorkspaceEventServiceError::Domain)
                })
                .transpose()?;
            let plan = RetentionPlan {
                expected_head: head,
                retain_from,
                remove_subscribers,
            };

            match self.store.apply_retention(workspace_id, &plan) {
                Ok(report) => return Ok(report),
                Err(WorkspaceEventStoreError::Conflict) => {}
                Err(error) => return Err(WorkspaceEventServiceError::Store(error)),
            }
        }

        Err(WorkspaceEventServiceError::Store(
            WorkspaceEventStoreError::Conflict,
        ))
    }
}
