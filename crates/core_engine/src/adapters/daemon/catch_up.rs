use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};

use crate::adapters::daemon::lifecycle::CapabilityDependency;
use crate::adapters::daemon::publication::{
    CommittedEventBatch, CommittedEventPublisher, PublicationCut, SnapshotEntry,
};
use crate::domain::extension_host::{ExtensionId, ExtensionProcessGeneration};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CatchUpError {
    UnknownExtension { extension_id: ExtensionId },
    DuplicateEpoch { extension_id: ExtensionId },
    ClosedEpoch { extension_id: ExtensionId },
    InvalidSequence,
    Cancelled { extension_id: ExtensionId },
    DeliveryFailed { extension_id: ExtensionId },
    FenceMismatch { extension_id: ExtensionId },
    FenceUnsupported { extension_id: ExtensionId },
    Overflow { extension_id: ExtensionId },
    BarrierClosed { extension_id: ExtensionId },
}

/// Runtime catch-up errors retain identity and a fixed public failure class.
/// Backend text is deliberately discarded at this adapter boundary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CatchUpFailure {
    pub extension_id: ExtensionId,
    pub error: CatchUpError,
    pub failure_class: super::lifecycle::StartupFailureClass,
    timeout_detail: Option<Box<extension_protocol::TimeoutDetail>>,
}
impl CatchUpFailure {
    pub fn protocol(extension_id: ExtensionId, error: CatchUpError) -> Self {
        let failure_class = if matches!(error, CatchUpError::Cancelled { .. }) {
            super::lifecycle::StartupFailureClass::Cancelled
        } else {
            super::lifecycle::StartupFailureClass::ExtensionProtocol
        };
        Self {
            extension_id,
            error,
            failure_class,
            timeout_detail: None,
        }
    }
    pub fn delivery(extension_id: ExtensionId, fault: &extension_protocol::ExtensionFault) -> Self {
        use super::lifecycle::StartupFailureClass;
        let failure_class = match fault {
            extension_protocol::ExtensionFault::Timeout { .. } => {
                StartupFailureClass::ExtensionTimeout
            }
            extension_protocol::ExtensionFault::Crashed { .. } => {
                StartupFailureClass::ExtensionCrash
            }
            _ => StartupFailureClass::ExtensionProtocol,
        };
        let timeout_detail = match fault {
            extension_protocol::ExtensionFault::Timeout { detail } => {
                Some(Box::new(detail.clone()))
            }
            _ => None,
        };
        Self {
            error: CatchUpError::DeliveryFailed {
                extension_id: extension_id.clone(),
            },
            extension_id,
            failure_class,
            timeout_detail,
        }
    }
    pub fn wire_fault(&self) -> extension_protocol::ExtensionFault {
        use super::lifecycle::StartupFailureClass;
        match (&self.failure_class, &self.timeout_detail) {
            (StartupFailureClass::ExtensionTimeout, Some(detail)) => {
                extension_protocol::ExtensionFault::Timeout {
                    detail: detail.as_ref().clone(),
                }
            }
            (StartupFailureClass::ExtensionTimeout, None) => {
                extension_protocol::ExtensionFault::ProtocolError {
                    message: "extension catch-up failed".into(),
                }
            }
            (StartupFailureClass::ExtensionCrash, _) => {
                extension_protocol::ExtensionFault::Crashed { code: None }
            }
            _ => extension_protocol::ExtensionFault::ProtocolError {
                message: "extension catch-up failed".into(),
            },
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ExtensionDependencyPolicy {
    dependencies: HashMap<ExtensionId, CapabilityDependency>,
    readiness_controls: HashMap<ExtensionId, HashSet<String>>,
}

impl ExtensionDependencyPolicy {
    pub fn new(
        dependencies: HashMap<ExtensionId, CapabilityDependency>,
        readiness_controls: HashMap<ExtensionId, HashSet<String>>,
    ) -> Self {
        Self {
            dependencies,
            readiness_controls,
        }
    }
    pub fn dependency_for(&self, extension_id: &ExtensionId) -> Option<CapabilityDependency> {
        self.dependencies.get(extension_id).copied()
    }
    pub fn is_readiness_control(&self, extension_id: &ExtensionId, tool_name: &str) -> bool {
        self.readiness_controls
            .get(extension_id)
            .is_some_and(|controls| controls.contains(tool_name))
    }

    fn has_explicit_controls(&self, extension_id: &ExtensionId) -> bool {
        self.readiness_controls.contains_key(extension_id)
    }
}

#[derive(Clone, Debug)]
pub struct CatchUpEpoch {
    extension_id: ExtensionId,
    epoch: u64,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(crate) struct ReloadCatchUp {
    pub(crate) extension_id: ExtensionId,
    pub(crate) candidate_generation: ExtensionProcessGeneration,
    pub(crate) cut: PublicationCut,
    pub(crate) capacity: NonZeroUsize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(dead_code)]
pub(crate) enum ReloadCatchUpError {
    AlreadyArmed,
    CapacityExceeded,
    GenerationMismatch,
    Cancelled,
}

impl CatchUpEpoch {
    pub fn extension_id(&self) -> &ExtensionId {
        &self.extension_id
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}

#[derive(Debug)]
struct EpochState {
    epoch: u64,
    watermark: u64,
    snapshot: Vec<SnapshotEntry>,
    batches: VecDeque<CommittedEventBatch>,
    delivered_through: u64,
    delivered_events: u64,
    ready: bool,
}

#[derive(Debug)]
struct ReloadState {
    candidate_generation: ExtensionProcessGeneration,
    snapshot: Vec<SnapshotEntry>,
    cut: PublicationCut,
    capacity: NonZeroUsize,
    buffered_events: usize,
    batches: VecDeque<CommittedEventBatch>,
}

#[derive(Debug, Default)]
struct CoordinatorState {
    closed: bool,
    last_accepted_sequence: u64,
    epochs: HashMap<ExtensionId, EpochState>,
    closed_extensions: HashSet<ExtensionId>,
    reloads: HashMap<ExtensionId, ReloadState>,
}

/// Owns replay queues and finite cuts. It never invokes child code while its lock is held.
pub struct ExtensionCatchUpCoordinator {
    publisher: Arc<CommittedEventPublisher>,
    dependency_policy: Arc<ExtensionDependencyPolicy>,
    state: Mutex<CoordinatorState>,
}

impl ExtensionCatchUpCoordinator {
    pub fn new(
        publisher: Arc<CommittedEventPublisher>,
        dependency_policy: Arc<ExtensionDependencyPolicy>,
    ) -> Self {
        Self {
            publisher,
            dependency_policy,
            state: Mutex::new(CoordinatorState::default()),
        }
    }

    pub fn begin(
        &self,
        extension_id: ExtensionId,
        snapshot: Vec<SnapshotEntry>,
    ) -> Result<CatchUpEpoch, CatchUpError> {
        if self
            .dependency_policy
            .dependency_for(&extension_id)
            .is_none()
        {
            return Err(CatchUpError::UnknownExtension { extension_id });
        }
        let watermark = self
            .publisher
            .capture_cut()
            .map_err(|_| CatchUpError::BarrierClosed {
                extension_id: extension_id.clone(),
            })?
            .sequence;
        let mut state = self.state.lock().expect("catch-up state poisoned");
        if state.closed {
            return Err(CatchUpError::BarrierClosed { extension_id });
        }
        if state.closed_extensions.contains(&extension_id) {
            return Err(CatchUpError::ClosedEpoch { extension_id });
        }
        if state.epochs.contains_key(&extension_id) {
            return Err(CatchUpError::DuplicateEpoch { extension_id });
        }
        let epoch = 1;
        state.epochs.insert(
            extension_id.clone(),
            EpochState {
                epoch,
                watermark,
                snapshot,
                batches: VecDeque::new(),
                delivered_through: watermark,
                delivered_events: 0,
                ready: false,
            },
        );
        Ok(CatchUpEpoch {
            extension_id,
            epoch,
        })
    }

    #[allow(dead_code)]
    pub(crate) fn begin_reload(
        &self,
        extension_id: ExtensionId,
        candidate_generation: ExtensionProcessGeneration,
        snapshot: Vec<SnapshotEntry>,
        cut: PublicationCut,
        capacity: NonZeroUsize,
    ) -> Result<ReloadCatchUp, ReloadCatchUpError> {
        let mut state = self.state.lock().expect("catch-up state poisoned");
        if state.reloads.contains_key(&extension_id) {
            return Err(ReloadCatchUpError::AlreadyArmed);
        }
        state.reloads.insert(
            extension_id.clone(),
            ReloadState {
                candidate_generation,
                snapshot,
                cut,
                capacity,
                buffered_events: 0,
                batches: VecDeque::new(),
            },
        );
        Ok(ReloadCatchUp {
            extension_id,
            candidate_generation,
            cut,
            capacity,
        })
    }

    #[allow(dead_code)]
    pub(crate) fn accept_reload_batch(
        &self,
        reload: &ReloadCatchUp,
        candidate_generation: ExtensionProcessGeneration,
        batch: CommittedEventBatch,
    ) -> Result<(), ReloadCatchUpError> {
        if candidate_generation != reload.candidate_generation {
            return Err(ReloadCatchUpError::GenerationMismatch);
        }
        let mut state = self.state.lock().expect("catch-up state poisoned");
        let Some(current) = state.reloads.get_mut(&reload.extension_id) else {
            return Err(ReloadCatchUpError::Cancelled);
        };
        if current.candidate_generation != reload.candidate_generation {
            return Err(ReloadCatchUpError::GenerationMismatch);
        }
        if batch.sequence <= current.cut.sequence {
            return Ok(());
        }

        let Some(buffered_events) = current
            .buffered_events
            .checked_add(batch.events.len())
            .filter(|buffered| *buffered <= current.capacity.get())
        else {
            state.reloads.remove(&reload.extension_id);
            return Err(ReloadCatchUpError::CapacityExceeded);
        };
        current.buffered_events = buffered_events;
        current.batches.push_back(batch);
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) fn take_reload_suffix(
        &self,
        reload: &ReloadCatchUp,
        candidate_generation: ExtensionProcessGeneration,
    ) -> Result<(Vec<SnapshotEntry>, Vec<CommittedEventBatch>), ReloadCatchUpError> {
        if candidate_generation != reload.candidate_generation {
            return Err(ReloadCatchUpError::GenerationMismatch);
        }
        let mut state = self.state.lock().expect("catch-up state poisoned");
        let Some(current) = state.reloads.get(&reload.extension_id) else {
            return Err(ReloadCatchUpError::Cancelled);
        };
        if current.candidate_generation != reload.candidate_generation {
            return Err(ReloadCatchUpError::GenerationMismatch);
        }
        let current = state
            .reloads
            .remove(&reload.extension_id)
            .expect("reload state checked above");
        Ok((current.snapshot, current.batches.into_iter().collect()))
    }

    #[allow(dead_code)]
    pub(crate) fn cancel_reload(
        &self,
        reload: &ReloadCatchUp,
        candidate_generation: ExtensionProcessGeneration,
    ) -> Result<(), ReloadCatchUpError> {
        if candidate_generation != reload.candidate_generation {
            return Err(ReloadCatchUpError::GenerationMismatch);
        }
        let mut state = self.state.lock().expect("catch-up state poisoned");
        let Some(current) = state.reloads.get(&reload.extension_id) else {
            return Err(ReloadCatchUpError::Cancelled);
        };
        if current.candidate_generation != reload.candidate_generation {
            return Err(ReloadCatchUpError::GenerationMismatch);
        }
        state.reloads.remove(&reload.extension_id);
        Ok(())
    }

    pub fn accept_committed_batch(&self, batch: CommittedEventBatch) -> Result<(), CatchUpError> {
        let mut state = self.state.lock().expect("catch-up state poisoned");
        if state.closed {
            return Err(CatchUpError::InvalidSequence);
        }
        let expected = state
            .last_accepted_sequence
            .checked_add(1)
            .ok_or(CatchUpError::InvalidSequence)?;
        if batch.sequence != expected {
            return Err(CatchUpError::InvalidSequence);
        }
        state.last_accepted_sequence = batch.sequence;
        for epoch in state.epochs.values_mut() {
            if !epoch.ready && batch.sequence > epoch.watermark {
                epoch.batches.push_back(batch.clone());
            }
        }
        Ok(())
    }

    pub fn deliver_through(
        &self,
        epoch: &CatchUpEpoch,
        cut: PublicationCut,
    ) -> Result<(), CatchUpError> {
        let mut state = self.state.lock().expect("catch-up state poisoned");
        let last_accepted = state.last_accepted_sequence;
        let current =
            state
                .epochs
                .get_mut(&epoch.extension_id)
                .ok_or_else(|| CatchUpError::ClosedEpoch {
                    extension_id: epoch.extension_id.clone(),
                })?;
        if current.epoch != epoch.epoch {
            return Err(CatchUpError::ClosedEpoch {
                extension_id: epoch.extension_id.clone(),
            });
        }
        if cut.sequence < current.delivered_through || cut.sequence > last_accepted {
            return Err(CatchUpError::InvalidSequence);
        }
        if current.delivered_events == 0 {
            current.delivered_events =
                u64::try_from(current.snapshot.len()).map_err(|_| CatchUpError::Overflow {
                    extension_id: epoch.extension_id.clone(),
                })?;
        }
        while current
            .batches
            .front()
            .is_some_and(|batch| batch.sequence <= cut.sequence)
        {
            let batch = current.batches.pop_front().expect("front checked");
            current.delivered_events = current
                .delivered_events
                .checked_add(batch.events.len() as u64)
                .ok_or_else(|| CatchUpError::Overflow {
                    extension_id: epoch.extension_id.clone(),
                })?;
            current.delivered_through = batch.sequence;
        }
        if current.delivered_through < cut.sequence {
            return Err(CatchUpError::InvalidSequence);
        }
        Ok(())
    }

    pub fn publish_ready(&self, epoch: CatchUpEpoch) -> Result<(), CatchUpError> {
        let mut state = self.state.lock().expect("catch-up state poisoned");
        let current =
            state
                .epochs
                .get_mut(&epoch.extension_id)
                .ok_or_else(|| CatchUpError::ClosedEpoch {
                    extension_id: epoch.extension_id.clone(),
                })?;
        if current.epoch != epoch.epoch {
            return Err(CatchUpError::FenceMismatch {
                extension_id: epoch.extension_id,
            });
        }
        let implicit_builtin_fence = matches!(epoch.extension_id.as_str(), "ast" | "lsp")
            && (!self
                .dependency_policy
                .has_explicit_controls(&epoch.extension_id)
                || current.delivered_events > 0);
        if !implicit_builtin_fence
            && !self
                .dependency_policy
                .is_readiness_control(&epoch.extension_id, "_tower_catch_up_fence")
        {
            return Err(CatchUpError::FenceUnsupported {
                extension_id: epoch.extension_id,
            });
        }
        current.ready = true;
        Ok(())
    }

    pub fn cancel(&self, epoch: CatchUpEpoch) -> Result<(), CatchUpError> {
        let mut state = self.state.lock().expect("catch-up state poisoned");
        let Some(current) = state.epochs.get(&epoch.extension_id) else {
            return Err(CatchUpError::ClosedEpoch {
                extension_id: epoch.extension_id,
            });
        };
        if current.epoch != epoch.epoch {
            return Err(CatchUpError::ClosedEpoch {
                extension_id: epoch.extension_id,
            });
        }
        state.epochs.remove(&epoch.extension_id);
        state.closed_extensions.insert(epoch.extension_id);
        Ok(())
    }

    pub fn close(&self) {
        self.state.lock().expect("catch-up state poisoned").closed = true;
    }
}

#[cfg(test)]
mod failure_tests {
    use super::*;
    use extension_protocol::{ExtensionFault, TimeoutDetail};

    #[test]
    fn delivery_timeout_preserves_the_original_owner_operation_and_budget() {
        let fault = ExtensionFault::Timeout {
            detail: TimeoutDetail {
                operation: "deliverEvent".to_owned(),
                layer: "host".to_owned(),
                budget_ms: 275,
            },
        };

        let failure = CatchUpFailure::delivery(ExtensionId::new("lsp"), &fault);

        assert_eq!(failure.wire_fault(), fault);
    }
}

#[cfg(test)]
mod reload_tests {
    use super::*;
    use crate::adapters::daemon::publication::CommittedFileEvent;
    use crate::domain::{FileId, RelativePath};

    fn coordinator(policy: ExtensionDependencyPolicy) -> ExtensionCatchUpCoordinator {
        ExtensionCatchUpCoordinator::new(
            Arc::new(CommittedEventPublisher::new(1)),
            Arc::new(policy),
        )
    }

    fn snapshot(path: &str, index: u32) -> SnapshotEntry {
        SnapshotEntry {
            file_id: FileId::new_for_testing(index, 1),
            path: RelativePath::new(path),
        }
    }

    fn batch(sequence: u64, path: &str) -> CommittedEventBatch {
        CommittedEventBatch {
            sequence,
            events: vec![CommittedFileEvent::Deleted {
                path: RelativePath::new(path),
            }],
        }
    }

    #[test]
    fn reload_catch_up_filters_post_cut_events_in_source_order() {
        let coordinator = coordinator(ExtensionDependencyPolicy::default());
        let extension_id = ExtensionId::new("reloadable");
        let generation = ExtensionProcessGeneration::new(2);
        let expected_snapshot = vec![snapshot("src/lib.rs", 7)];
        let reload = coordinator
            .begin_reload(
                extension_id,
                generation,
                expected_snapshot.clone(),
                PublicationCut { sequence: 10 },
                NonZeroUsize::new(2).unwrap(),
            )
            .unwrap();

        coordinator
            .accept_reload_batch(&reload, generation, batch(10, "src/before.rs"))
            .unwrap();
        coordinator
            .accept_reload_batch(&reload, generation, batch(11, "src/first.rs"))
            .unwrap();
        coordinator
            .accept_reload_batch(&reload, generation, batch(12, "src/second.rs"))
            .unwrap();

        let (actual_snapshot, suffix) =
            coordinator.take_reload_suffix(&reload, generation).unwrap();
        assert_eq!(actual_snapshot.len(), 1);
        assert_eq!(actual_snapshot[0].file_id, expected_snapshot[0].file_id);
        assert_eq!(actual_snapshot[0].path, expected_snapshot[0].path);
        assert_eq!(
            suffix
                .iter()
                .map(|entry| entry.sequence)
                .collect::<Vec<_>>(),
            vec![11, 12]
        );
    }

    #[test]
    fn reload_catch_up_overflow_aborts_and_removes_candidate_buffer() {
        let extension_id = ExtensionId::new("reloadable");
        let mut dependencies = HashMap::new();
        dependencies.insert(extension_id.clone(), CapabilityDependency::Workspace);
        let coordinator = coordinator(ExtensionDependencyPolicy::new(dependencies, HashMap::new()));
        let active = coordinator.begin(extension_id.clone(), Vec::new()).unwrap();
        coordinator
            .accept_committed_batch(batch(1, "src/active.rs"))
            .unwrap();
        let generation = ExtensionProcessGeneration::new(2);
        let reload = coordinator
            .begin_reload(
                extension_id,
                generation,
                Vec::new(),
                PublicationCut { sequence: 5 },
                NonZeroUsize::new(1).unwrap(),
            )
            .unwrap();

        coordinator
            .accept_reload_batch(&reload, generation, batch(6, "src/first.rs"))
            .unwrap();
        assert_eq!(
            coordinator.accept_reload_batch(&reload, generation, batch(7, "src/overflow.rs")),
            Err(ReloadCatchUpError::CapacityExceeded)
        );
        assert!(matches!(
            coordinator.take_reload_suffix(&reload, generation),
            Err(ReloadCatchUpError::Cancelled)
        ));
        coordinator
            .deliver_through(&active, PublicationCut { sequence: 1 })
            .expect("candidate overflow must not remove active catch-up state");
    }

    #[test]
    fn reload_catch_up_cancel_removes_only_candidate_state() {
        let extension_id = ExtensionId::new("reloadable");
        let mut dependencies = HashMap::new();
        dependencies.insert(extension_id.clone(), CapabilityDependency::Workspace);
        let coordinator = coordinator(ExtensionDependencyPolicy::new(dependencies, HashMap::new()));
        let active = coordinator.begin(extension_id.clone(), Vec::new()).unwrap();
        coordinator
            .accept_committed_batch(batch(1, "src/active.rs"))
            .unwrap();
        let generation = ExtensionProcessGeneration::new(2);
        let reload = coordinator
            .begin_reload(
                extension_id,
                generation,
                Vec::new(),
                PublicationCut { sequence: 0 },
                NonZeroUsize::new(2).unwrap(),
            )
            .unwrap();
        coordinator
            .accept_reload_batch(&reload, generation, batch(1, "src/candidate.rs"))
            .unwrap();

        coordinator.cancel_reload(&reload, generation).unwrap();
        assert_eq!(
            coordinator.accept_reload_batch(&reload, generation, batch(2, "src/after-cancel.rs")),
            Err(ReloadCatchUpError::Cancelled)
        );
        assert!(matches!(
            coordinator.take_reload_suffix(&reload, generation),
            Err(ReloadCatchUpError::Cancelled)
        ));

        coordinator
            .deliver_through(&active, PublicationCut { sequence: 1 })
            .expect("candidate cancellation must not remove active catch-up state");
    }

    #[test]
    fn reload_catch_up_rejects_duplicate_arm_and_wrong_generation() {
        let coordinator = coordinator(ExtensionDependencyPolicy::default());
        let extension_id = ExtensionId::new("reloadable");
        let generation = ExtensionProcessGeneration::new(2);
        let wrong_generation = ExtensionProcessGeneration::new(3);
        let reload = coordinator
            .begin_reload(
                extension_id.clone(),
                generation,
                Vec::new(),
                PublicationCut { sequence: 10 },
                NonZeroUsize::new(2).unwrap(),
            )
            .unwrap();

        assert!(matches!(
            coordinator.begin_reload(
                extension_id,
                wrong_generation,
                Vec::new(),
                PublicationCut { sequence: 10 },
                NonZeroUsize::new(2).unwrap(),
            ),
            Err(ReloadCatchUpError::AlreadyArmed)
        ));
        assert_eq!(
            coordinator.accept_reload_batch(&reload, wrong_generation, batch(11, "src/wrong.rs")),
            Err(ReloadCatchUpError::GenerationMismatch)
        );
        assert!(matches!(
            coordinator.take_reload_suffix(&reload, wrong_generation),
            Err(ReloadCatchUpError::GenerationMismatch)
        ));
        assert_eq!(
            coordinator.cancel_reload(&reload, wrong_generation),
            Err(ReloadCatchUpError::GenerationMismatch)
        );

        coordinator
            .accept_reload_batch(&reload, generation, batch(11, "src/valid.rs"))
            .unwrap();
        let (_, suffix) = coordinator.take_reload_suffix(&reload, generation).unwrap();
        assert_eq!(
            suffix
                .iter()
                .map(|entry| entry.sequence)
                .collect::<Vec<_>>(),
            vec![11]
        );
    }
}
