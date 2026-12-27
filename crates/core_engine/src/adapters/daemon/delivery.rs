//! Per-extension FIFO owner. Commit producers only enqueue; child I/O belongs
//! to the joined worker, outside publication and authoritative state locks.
use std::collections::VecDeque;
use std::num::NonZeroUsize;
#[cfg(test)]
use std::sync::Condvar;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Instant;

use extension_protocol::{Event, ExtensionFault, ExtensionManifest, InitResult};
use serde_json::Value;

use super::catch_up::{
    CatchUpError, CatchUpFailure, ExtensionCatchUpCoordinator, ExtensionDependencyPolicy,
    ReloadCatchUp, ReloadCatchUpError,
};
use super::publication::{
    CommittedEventBatch, CommittedEventPublisher, CommittedFileEvent, PublicationCut, SnapshotEntry,
};
use crate::application::extension_reload::ReloadActivation;
use crate::domain::extension_host::{ExtensionCallError, ExtensionInstance};
use crate::domain::extension_host::{ExtensionId, ExtensionProcessGeneration, WeakExtensionSlot};

const MAX_PENDING_EVENTS: usize = 65_536;

enum Command {
    Batch(CommittedEventBatch),
    Cut(mpsc::Sender<Result<u64, (u64, CatchUpFailure)>>),
    Active,
    BeginReload {
        candidate_generation: ExtensionProcessGeneration,
        snapshot: Vec<SnapshotEntry>,
        cut: PublicationCut,
        capacity: NonZeroUsize,
        ack: mpsc::Sender<Result<(), CatchUpFailure>>,
    },
    CatchUp {
        candidate_generation: ExtensionProcessGeneration,
        instance: Arc<Mutex<Box<dyn ExtensionInstance>>>,
        ack: mpsc::Sender<Result<(), CatchUpFailure>>,
    },
    Activate {
        activation: Arc<ReloadActivation>,
        candidate_generation: ExtensionProcessGeneration,
        ack: mpsc::Sender<Result<(), CatchUpFailure>>,
    },
    AbortReload {
        candidate_generation: ExtensionProcessGeneration,
        ack: mpsc::Sender<Result<(), CatchUpFailure>>,
    },
    CallBarrier(mpsc::Sender<()>),
    Event(Event, mpsc::Sender<Result<(), ExtensionFault>>),
    Shutdown,
}

pub(crate) type ReloadDeliveryAck = mpsc::Receiver<Result<(), CatchUpFailure>>;
type ReloadCandidateRoute = (
    Arc<AtomicU64>,
    Arc<Mutex<Box<dyn ExtensionInstance>>>,
    Arc<AtomicU64>,
    Arc<Mutex<Option<WeakExtensionSlot>>>,
);

pub(crate) struct ExtensionDelivery {
    sender: mpsc::Sender<Command>,
    extension_id: ExtensionId,
    cut_started: AtomicBool,
    cancelled: Arc<AtomicBool>,
    queued_events: Arc<AtomicUsize>,
    failure: Arc<Mutex<Option<CatchUpFailure>>>,
    transferred: Arc<AtomicBool>,
    #[cfg(test)]
    activation_ack_paused: Arc<AtomicBool>,
    #[cfg(test)]
    activation_commit_paused: Arc<AtomicBool>,
    #[cfg(test)]
    activation_ack_barrier: Arc<(Mutex<()>, Condvar)>,
    #[cfg(test)]
    activation_ack_closed: Arc<AtomicBool>,
}

fn protocol_failure() -> ExtensionFault {
    ExtensionFault::ProtocolError {
        message: "extension delivery ordering failed".to_owned(),
    }
}

const CALL_CANCEL_POLL: std::time::Duration = std::time::Duration::from_millis(5);

// A later event can acquire the instance immediately after the FIFO barrier.
fn lock_for_call<'a, T>(
    instance: &'a Mutex<T>,
    cancellation: &dyn crate::domain::CancellationSignal,
) -> Result<std::sync::MutexGuard<'a, T>, ExtensionCallError> {
    loop {
        if cancellation.is_cancelled() {
            return Err(ExtensionCallError::Cancelled);
        }
        match instance.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::Poisoned(error)) => return Ok(error.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => std::thread::sleep(CALL_CANCEL_POLL),
        }
    }
}

impl ExtensionDelivery {
    fn wait_for_call_barrier(
        &self,
        cancellation: &dyn crate::domain::CancellationSignal,
    ) -> Result<(), ExtensionCallError> {
        let (sender, receiver) = mpsc::channel();
        self.sender
            .send(Command::CallBarrier(sender))
            .map_err(|_| ExtensionCallError::Fault(protocol_failure()))?;
        loop {
            if cancellation.is_cancelled() {
                return Err(ExtensionCallError::Cancelled);
            }
            match receiver.recv_timeout(CALL_CANCEL_POLL) {
                Ok(()) => return Ok(()),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(ExtensionCallError::Fault(protocol_failure()));
                }
            }
        }
    }

    pub(crate) fn enqueue(&self, batch: CommittedEventBatch) {
        let event_count = batch.events.len();
        if self
            .queued_events
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                count
                    .checked_add(event_count)
                    .filter(|count| *count <= MAX_PENDING_EVENTS)
            })
            .is_err()
        {
            *self.failure.lock().unwrap_or_else(|p| p.into_inner()) =
                Some(CatchUpFailure::protocol(
                    self.extension_id.clone(),
                    CatchUpError::Overflow {
                        extension_id: self.extension_id.clone(),
                    },
                ));
            return;
        }
        if self.sender.send(Command::Batch(batch)).is_err() {
            *self.failure.lock().unwrap_or_else(|p| p.into_inner()) =
                Some(CatchUpFailure::protocol(
                    self.extension_id.clone(),
                    CatchUpError::BarrierClosed {
                        extension_id: self.extension_id.clone(),
                    },
                ));
        }
    }

    /// Called under the publication gate: this marker follows every batch
    /// committed through C and precedes every batch after C.
    pub(crate) fn cut(&self) -> mpsc::Receiver<Result<u64, (u64, CatchUpFailure)>> {
        let (sender, receiver) = mpsc::channel();
        let error = if self.cancelled.load(Ordering::Acquire) {
            Some(CatchUpError::Cancelled {
                extension_id: self.extension_id.clone(),
            })
        } else if self.cut_started.swap(true, Ordering::AcqRel) {
            Some(CatchUpError::ClosedEpoch {
                extension_id: self.extension_id.clone(),
            })
        } else {
            None
        };
        if let Some(error) = error {
            let _ = sender.send(Err((
                0,
                CatchUpFailure::protocol(self.extension_id.clone(), error),
            )));
        } else if let Err(error) = self.sender.send(Command::Cut(sender))
            && let Command::Cut(sender) = error.0
        {
            let _ = sender.send(Err((
                0,
                CatchUpFailure::protocol(
                    self.extension_id.clone(),
                    CatchUpError::BarrierClosed {
                        extension_id: self.extension_id.clone(),
                    },
                ),
            )));
        }
        receiver
    }

    pub(crate) fn activate(&self) {
        let _ = self.sender.send(Command::Active);
    }

    pub(crate) fn begin_reload(
        &self,
        candidate_generation: ExtensionProcessGeneration,
        snapshot: Vec<SnapshotEntry>,
        cut: PublicationCut,
        capacity: NonZeroUsize,
    ) -> ReloadDeliveryAck {
        let (ack, receiver) = mpsc::channel();
        self.send_reload_command(
            Command::BeginReload {
                candidate_generation,
                snapshot,
                cut,
                capacity,
                ack,
            },
            receiver,
        )
    }

    pub(crate) fn catch_up_reload(
        &self,
        candidate_generation: ExtensionProcessGeneration,
        instance: Arc<Mutex<Box<dyn ExtensionInstance>>>,
    ) -> ReloadDeliveryAck {
        let (ack, receiver) = mpsc::channel();
        self.send_reload_command(
            Command::CatchUp {
                candidate_generation,
                instance,
                ack,
            },
            receiver,
        )
    }

    pub(crate) fn activate_reload(
        &self,
        activation: Arc<ReloadActivation>,
        candidate_generation: ExtensionProcessGeneration,
    ) -> ReloadDeliveryAck {
        let (ack, receiver) = mpsc::channel();
        self.send_reload_command(
            Command::Activate {
                activation,
                candidate_generation,
                ack,
            },
            receiver,
        )
    }

    pub(crate) fn abort_reload(
        &self,
        candidate_generation: ExtensionProcessGeneration,
    ) -> ReloadDeliveryAck {
        let (ack, receiver) = mpsc::channel();
        self.send_reload_command(
            Command::AbortReload {
                candidate_generation,
                ack,
            },
            receiver,
        )
    }

    fn send_reload_command(
        &self,
        command: Command,
        receiver: ReloadDeliveryAck,
    ) -> ReloadDeliveryAck {
        if self.cancelled.load(Ordering::Acquire) {
            acknowledge_closed(command, &self.extension_id);
        } else if let Err(error) = self.sender.send(command) {
            acknowledge_closed(error.0, &self.extension_id);
        }
        receiver
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let _ = self.sender.send(Command::Shutdown);
    }

    #[cfg(test)]
    fn pause_activation_ack(&self) {
        self.activation_ack_paused.store(true, Ordering::Release);
    }

    #[cfg(test)]
    fn pause_activation_commit(&self) {
        self.activation_commit_paused.store(true, Ordering::Release);
    }

    #[cfg(test)]
    fn resume_activation_commit(&self) {
        self.activation_commit_paused
            .store(false, Ordering::Release);
        self.activation_ack_barrier.1.notify_all();
    }

    #[cfg(test)]
    fn resume_activation_ack(&self) {
        self.activation_ack_paused.store(false, Ordering::Release);
        self.activation_ack_barrier.1.notify_all();
    }

    #[cfg(test)]
    fn activation_ack_was_closed(&self) -> bool {
        self.activation_ack_closed.load(Ordering::Acquire)
    }
}

pub(crate) struct OrderedExtension {
    manifest: ExtensionManifest,
    contract_source: Option<(ExtensionManifest, InitResult)>,
    instance: Arc<Mutex<Box<dyn ExtensionInstance>>>,
    delivery: Arc<ExtensionDelivery>,
    worker: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct DeliveryHandover {
    reload: Option<ReloadCatchUp>,
    reload_failure: Option<(ExtensionProcessGeneration, CatchUpFailure)>,
    candidate: Option<ReloadCandidateRoute>,
    candidate_active: bool,
}

impl DeliveryHandover {
    fn activate(
        &mut self,
        delivery: &Arc<ExtensionDelivery>,
        activation: &ReloadActivation,
        candidate_generation: ExtensionProcessGeneration,
    ) -> Result<(), CatchUpFailure> {
        let failure = |reason| map_reload_error(&delivery.extension_id, reason);
        if let Some((generation, error)) = &self.reload_failure
            && *generation == candidate_generation
        {
            return Err(error.clone());
        }
        let route = self
            .candidate
            .as_ref()
            .ok_or_else(|| failure(ReloadCatchUpError::Cancelled))?;
        if route.0.load(Ordering::Acquire) != candidate_generation.get() {
            return Err(failure(ReloadCatchUpError::GenerationMismatch));
        }
        #[cfg(test)]
        if delivery.activation_commit_paused.load(Ordering::Acquire) {
            let mut guard = delivery
                .activation_ack_barrier
                .0
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            while delivery.activation_commit_paused.load(Ordering::Acquire) {
                guard = delivery
                    .activation_ack_barrier
                    .1
                    .wait(guard)
                    .unwrap_or_else(|poison| poison.into_inner());
            }
        }

        if delivery.cancelled.load(Ordering::Acquire) || Instant::now() >= activation.deadline() {
            return Err(failure(ReloadCatchUpError::Cancelled));
        }
        let slot = activation.slot();
        activation
            .commit_with(|generation| {
                *route.3.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(slot);
                let (manifest, contract_source) = {
                    let instance = route.1.lock().unwrap_or_else(|poison| poison.into_inner());
                    (
                        instance.manifest().clone(),
                        instance.initialized_contract_source(),
                    )
                };
                generation.replace_routing_instance(Box::new(OrderedCandidateRoute {
                    manifest,
                    contract_source,
                    instance: route.clone(),
                    delivery: Arc::clone(delivery),
                }))
            })
            .map_err(|_| failure(ReloadCatchUpError::GenerationMismatch))?;
        self.candidate_active = true;
        delivery.transferred.store(true, Ordering::Release);
        Ok(())
    }

    fn catch_up(
        &mut self,
        catch_up: &ExtensionCatchUpCoordinator,
        extension_id: &ExtensionId,
        candidate_generation: ExtensionProcessGeneration,
        candidate_instance: Arc<Mutex<Box<dyn ExtensionInstance>>>,
        cancelled: &AtomicBool,
    ) -> Result<(), CatchUpFailure> {
        if let Some((generation, failure)) = self.reload_failure.take() {
            if generation == candidate_generation {
                self.reload = None;
                Err(failure)
            } else {
                self.reload_failure = Some((generation, failure));
                Err(map_reload_error(
                    extension_id,
                    ReloadCatchUpError::GenerationMismatch,
                ))
            }
        } else if let Some(armed) = self.reload.as_ref() {
            match catch_up.take_reload_suffix(armed, candidate_generation) {
                Ok((snapshot, batches)) => {
                    let subscriptions = candidate_instance
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .manifest()
                        .events
                        .subscribe
                        .clone();
                    let sequence = Arc::new(AtomicU64::new(0));
                    let replay = replay_candidate(
                        extension_id,
                        &candidate_instance,
                        CandidateDeliveryMetadata {
                            generation: candidate_generation,
                            sequence: &sequence,
                        },
                        &subscriptions,
                        snapshot,
                        batches,
                        cancelled,
                    );
                    self.reload = None;
                    if replay.is_ok() {
                        self.candidate = Some((
                            Arc::new(AtomicU64::new(candidate_generation.get())),
                            candidate_instance,
                            sequence,
                            Arc::new(Mutex::new(None)),
                        ));
                    }
                    replay
                }
                Err(error) => Err(map_reload_error(extension_id, error)),
            }
        } else {
            Err(map_reload_error(
                extension_id,
                ReloadCatchUpError::Cancelled,
            ))
        }
    }
}

struct OrderedCandidateRoute {
    manifest: ExtensionManifest,
    contract_source: Option<(ExtensionManifest, InitResult)>,
    instance: ReloadCandidateRoute,
    delivery: Arc<ExtensionDelivery>,
}

impl ExtensionInstance for OrderedCandidateRoute {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn initialized_contract_source(&self) -> Option<(ExtensionManifest, InitResult)> {
        self.contract_source.clone()
    }

    fn call_tool(
        &mut self,
        name: &str,
        params: Value,
        cancellation: &dyn crate::domain::CancellationSignal,
    ) -> Result<Value, ExtensionCallError> {
        self.delivery.wait_for_call_barrier(cancellation)?;
        let mut instance = lock_for_call(&self.instance.1, cancellation)?;
        let result = instance.call_tool(name, params, cancellation);
        self.sync_generation();
        result
    }

    fn deliver_event(&mut self, event: Event) -> Result<(), ExtensionFault> {
        let mut instance = self
            .instance
            .1
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let generation = ExtensionProcessGeneration::new(self.instance.0.load(Ordering::Acquire));
        let sequence = self.instance.2.fetch_add(1, Ordering::Relaxed) + 1;
        record_fixture_event_metadata(&**instance, generation, sequence, &event)?;
        let result = instance.deliver_event(event);
        self.sync_generation();
        result
    }

    fn shutdown(&mut self) {
        self.instance
            .1
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .shutdown();
    }
}

impl OrderedCandidateRoute {
    fn sync_generation(&self) {
        sync_candidate_generation(&self.instance);
    }
}

fn sync_candidate_generation(route: &ReloadCandidateRoute) {
    let slot = route
        .3
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    let Some(slot) = slot.and_then(|slot| slot.upgrade()) else {
        return;
    };
    let generation = slot.current_generation().generation().get();
    let previous = route.0.swap(generation, Ordering::AcqRel);
    if previous != generation {
        route.2.store(0, Ordering::Release);
    }
}

impl OrderedExtension {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn spawn(
        instance: Box<dyn ExtensionInstance>,
        publisher: Arc<CommittedEventPublisher>,
        snapshot: Vec<SnapshotEntry>,
        preparing: bool,
    ) -> std::io::Result<(Box<dyn ExtensionInstance>, Arc<ExtensionDelivery>)> {
        let catch_up = Arc::new(ExtensionCatchUpCoordinator::new(
            Arc::clone(&publisher),
            Arc::new(ExtensionDependencyPolicy::new(
                std::collections::HashMap::new(),
                std::collections::HashMap::new(),
            )),
        ));
        Self::spawn_with_catch_up(instance, publisher, snapshot, preparing, catch_up)
    }

    pub(crate) fn spawn_with_catch_up(
        instance: Box<dyn ExtensionInstance>,
        publisher: Arc<CommittedEventPublisher>,
        snapshot: Vec<SnapshotEntry>,
        preparing: bool,
        catch_up: Arc<ExtensionCatchUpCoordinator>,
    ) -> std::io::Result<(Box<dyn ExtensionInstance>, Arc<ExtensionDelivery>)> {
        let watermark = publisher
            .capture_cut()
            .map_err(|_| std::io::Error::other("publication is closed"))?
            .sequence;
        let manifest = instance.manifest().clone();
        let contract_source = instance.initialized_contract_source();
        let instance = Arc::new(Mutex::new(instance));
        let worker_instance = Arc::clone(&instance);
        let extension_id = ExtensionId::new(&manifest.name);
        let subscriptions = manifest.events.subscribe.clone();
        let (sender, receiver) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let failure = Arc::new(Mutex::new(None));
        let queued_events = Arc::new(AtomicUsize::new(0));
        let transferred = Arc::new(AtomicBool::new(false));
        #[cfg(test)]
        let activation_ack_paused = Arc::new(AtomicBool::new(false));
        #[cfg(test)]
        let activation_commit_paused = Arc::new(AtomicBool::new(false));
        #[cfg(test)]
        let activation_ack_barrier = Arc::new((Mutex::new(()), Condvar::new()));
        #[cfg(test)]
        let activation_ack_closed = Arc::new(AtomicBool::new(false));
        let delivery = Arc::new(ExtensionDelivery {
            sender,
            extension_id: extension_id.clone(),
            cut_started: AtomicBool::new(false),
            cancelled: Arc::clone(&cancelled),
            queued_events: Arc::clone(&queued_events),
            failure: Arc::clone(&failure),
            transferred: Arc::clone(&transferred),
            #[cfg(test)]
            activation_ack_paused: Arc::clone(&activation_ack_paused),
            #[cfg(test)]
            activation_commit_paused: Arc::clone(&activation_commit_paused),
            #[cfg(test)]
            activation_ack_barrier: Arc::clone(&activation_ack_barrier),
            #[cfg(test)]
            activation_ack_closed: Arc::clone(&activation_ack_closed),
        });
        let worker_delivery = Arc::clone(&delivery);
        let worker = std::thread::Builder::new()
            .name("extension-delivery".to_owned())
            .spawn(move || {
                // Spawn and subscription installation happen under this gate. Do
                // not run a child callback until the snapshot cut is released.
                drop(publisher.commit_lock());
                let mut last_sequence = watermark;
                let mut processed = 0u64;
                let mut accepted = if subscriptions
                    .iter()
                    .any(|subscription| subscription == "event/fileIndexed")
                {
                    snapshot.len() as u64
                } else {
                    0
                };
                let mut pending = VecDeque::new();
                let mut active = !preparing;
                let mut handover = DeliveryHandover::default();
                for entry in snapshot {
                    if cancelled.load(Ordering::Acquire) {
                        *failure.lock().unwrap_or_else(|p| p.into_inner()) =
                            Some(CatchUpFailure::protocol(
                                extension_id.clone(),
                                CatchUpError::Cancelled {
                                    extension_id: extension_id.clone(),
                                },
                            ));
                        break;
                    }
                    deliver(
                        &mut **worker_instance
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner()),
                        &subscriptions,
                        Event::FileIndexed {
                            file_id: entry.file_id.index() as u64,
                            path: entry.path.as_str().to_owned(),
                        },
                        &failure,
                        &mut processed,
                    );
                }
                while let Ok(command) = receiver.recv() {
                    if cancelled.load(Ordering::Acquire) {
                        break;
                    }
                    // Producers enqueue before releasing their commit guards.
                    drop(publisher.commit_lock());
                    match command {
                        Command::Batch(batch) => {
                            queued_events.fetch_sub(batch.events.len(), Ordering::AcqRel);
                            if last_sequence.checked_add(1) != Some(batch.sequence) {
                                *failure.lock().unwrap_or_else(|p| p.into_inner()) =
                                    Some(CatchUpFailure::protocol(
                                        extension_id.clone(),
                                        CatchUpError::InvalidSequence,
                                    ));
                            }
                            last_sequence = batch.sequence;
                            let relevant = batch
                                .events
                                .iter()
                                .filter(|event| subscribed(&subscriptions, event))
                                .cloned()
                                .collect::<Vec<_>>();
                            if let Some(armed) = handover.reload.as_ref()
                                && let Err(error) = catch_up.accept_reload_batch(
                                    armed,
                                    armed.candidate_generation,
                                    CommittedEventBatch {
                                        sequence: batch.sequence,
                                        events: relevant.clone(),
                                    },
                                )
                            {
                                handover.reload_failure = Some((
                                    armed.candidate_generation,
                                    map_reload_error(&extension_id, error),
                                ));
                            }
                            for event in batch.events {
                                if cancelled.load(Ordering::Acquire) {
                                    *failure.lock().unwrap_or_else(|p| p.into_inner()) =
                                        Some(CatchUpFailure::protocol(
                                            extension_id.clone(),
                                            CatchUpError::Cancelled {
                                                extension_id: extension_id.clone(),
                                            },
                                        ));
                                    break;
                                }
                                if active && !handover.candidate_active {
                                    deliver(
                                        &mut **worker_instance
                                            .lock()
                                            .unwrap_or_else(|poison| poison.into_inner()),
                                        &subscriptions,
                                        wire_event(event),
                                        &failure,
                                        &mut processed,
                                    );
                                } else if pending.len() < MAX_PENDING_EVENTS {
                                    pending.push_back(event);
                                } else {
                                    *failure.lock().unwrap_or_else(|p| p.into_inner()) =
                                        Some(CatchUpFailure::protocol(
                                            extension_id.clone(),
                                            CatchUpError::Overflow {
                                                extension_id: extension_id.clone(),
                                            },
                                        ));
                                }
                            }
                            if let Some(route) = handover.candidate.as_ref() {
                                for event in relevant {
                                    let event = wire_event(event);
                                    let mut instance =
                                        route.1.lock().unwrap_or_else(|poison| poison.into_inner());
                                    let generation = ExtensionProcessGeneration::new(
                                        route.0.load(Ordering::Acquire),
                                    );
                                    let sequence = route.2.fetch_add(1, Ordering::Relaxed) + 1;
                                    let delivered = record_fixture_event_metadata(
                                        &**instance,
                                        generation,
                                        sequence,
                                        &event,
                                    )
                                    .and_then(|()| instance.deliver_event(event));
                                    sync_candidate_generation(route);
                                    if let Err(fault) = delivered {
                                        handover.reload_failure = Some((
                                            generation,
                                            CatchUpFailure::delivery(extension_id.clone(), &fault),
                                        ));
                                        break;
                                    }
                                }
                            }
                        }
                        Command::Cut(response) => {
                            let additional = pending
                                .iter()
                                .filter(|event| {
                                    let method = match event {
                                        CommittedFileEvent::Indexed { .. } => "event/fileIndexed",
                                        CommittedFileEvent::Changed { .. } => "event/fileChanged",
                                        CommittedFileEvent::Deleted { .. } => "event/fileDeleted",
                                    };
                                    subscriptions
                                        .iter()
                                        .any(|subscription| subscription == method)
                                })
                                .count() as u64;
                            if let Some(total) = accepted.checked_add(additional) {
                                accepted = total;
                            } else {
                                *failure.lock().unwrap_or_else(|p| p.into_inner()) =
                                    Some(CatchUpFailure::protocol(
                                        extension_id.clone(),
                                        CatchUpError::Overflow {
                                            extension_id: extension_id.clone(),
                                        },
                                    ));
                            }
                            drain(
                                &mut **worker_instance
                                    .lock()
                                    .unwrap_or_else(|poison| poison.into_inner()),
                                &subscriptions,
                                &mut pending,
                                &failure,
                                &mut processed,
                                &cancelled,
                            );
                            let result = failure
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .clone()
                                .map_or(Ok(accepted), |fault| Err((accepted, fault)));
                            let _ = response.send(result);
                        }
                        Command::Active => {
                            drain(
                                &mut **worker_instance
                                    .lock()
                                    .unwrap_or_else(|poison| poison.into_inner()),
                                &subscriptions,
                                &mut pending,
                                &failure,
                                &mut processed,
                                &cancelled,
                            );
                            active = true;
                        }
                        Command::BeginReload {
                            candidate_generation,
                            snapshot,
                            cut,
                            capacity,
                            ack,
                        } => {
                            let result = catch_up
                                .begin_reload(
                                    extension_id.clone(),
                                    candidate_generation,
                                    snapshot,
                                    cut,
                                    capacity,
                                )
                                .map(|armed| {
                                    handover.reload = Some(armed);
                                    handover.reload_failure = None;
                                    handover.candidate = None;
                                    handover.candidate_active = false;
                                })
                                .map_err(|error| map_reload_error(&extension_id, error));
                            let _ = ack.send(result);
                        }
                        Command::CatchUp {
                            candidate_generation,
                            instance: candidate_instance,
                            ack,
                        } => {
                            let result = handover.catch_up(
                                &catch_up,
                                &extension_id,
                                candidate_generation,
                                candidate_instance,
                                &cancelled,
                            );
                            let _ = ack.send(result);
                        }
                        Command::Activate {
                            activation,
                            candidate_generation,
                            ack,
                        } => {
                            let result = handover.activate(
                                &worker_delivery,
                                &activation,
                                candidate_generation,
                            );
                            if result.is_err() {
                                handover.candidate = None;
                            }
                            #[cfg(test)]
                            if activation_ack_paused.load(Ordering::Acquire) {
                                let mut guard = activation_ack_barrier
                                    .0
                                    .lock()
                                    .unwrap_or_else(|poison| poison.into_inner());
                                while activation_ack_paused.load(Ordering::Acquire) {
                                    guard = activation_ack_barrier
                                        .1
                                        .wait(guard)
                                        .unwrap_or_else(|poison| poison.into_inner());
                                }
                            }
                            if ack.send(result).is_err() {
                                #[cfg(test)]
                                activation_ack_closed.store(true, Ordering::Release);
                            }
                        }
                        Command::AbortReload {
                            candidate_generation,
                            ack,
                        } => {
                            let result =
                                if let Some(armed) = handover.reload.as_ref() {
                                    catch_up
                                        .cancel_reload(armed, candidate_generation)
                                        .map_err(|error| map_reload_error(&extension_id, error))
                                } else if handover.candidate.as_ref().is_some_and(|route| {
                                    route.0.load(Ordering::Acquire) == candidate_generation.get()
                                }) || handover.reload_failure.as_ref().is_some_and(
                                    |(generation, _)| *generation == candidate_generation,
                                ) {
                                    Ok(())
                                } else {
                                    Err(map_reload_error(
                                        &extension_id,
                                        ReloadCatchUpError::Cancelled,
                                    ))
                                };
                            handover.reload = None;
                            handover.reload_failure = None;
                            if !handover.candidate_active {
                                handover.candidate = None;
                            }
                            let _ = ack.send(result);
                        }
                        Command::CallBarrier(response) => {
                            let _ = response.send(());
                        }
                        Command::Event(event, response) => {
                            let _ = response.send(
                                worker_instance
                                    .lock()
                                    .unwrap_or_else(|poison| poison.into_inner())
                                    .deliver_event(event),
                            );
                        }
                        Command::Shutdown => break,
                    }
                }
                worker_instance
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .shutdown();
            })?;
        Ok((
            Box::new(Self {
                manifest,
                contract_source,
                instance,
                delivery: Arc::clone(&delivery),
                worker: Some(worker),
            }),
            delivery,
        ))
    }
}

fn wire_event(event: CommittedFileEvent) -> Event {
    match event {
        CommittedFileEvent::Indexed { file_id, path } => Event::FileIndexed {
            file_id: file_id.index() as u64,
            path: path.as_str().to_owned(),
        },
        CommittedFileEvent::Changed { file_id, path } => Event::FileChanged {
            file_id: file_id.index() as u64,
            path: path.as_str().to_owned(),
        },
        CommittedFileEvent::Deleted { path } => Event::FileDeleted {
            path: path.as_str().to_owned(),
        },
    }
}

fn deliver(
    instance: &mut dyn ExtensionInstance,
    subscriptions: &[String],
    event: Event,
    failure: &Mutex<Option<CatchUpFailure>>,
    processed: &mut u64,
) {
    let method = match &event {
        Event::FileIndexed { .. } => "event/fileIndexed",
        Event::FileChanged { .. } => "event/fileChanged",
        Event::FileDeleted { .. } => "event/fileDeleted",
    };
    if !subscriptions
        .iter()
        .any(|subscription| subscription == method)
    {
        return;
    }
    if failure.lock().unwrap_or_else(|p| p.into_inner()).is_some() {
        return;
    }
    #[cfg(feature = "startup-test-hooks")]
    {
        let Some(sequence) = processed.checked_add(1) else {
            let extension_id = ExtensionId::new(&instance.manifest().name);
            *failure.lock().unwrap_or_else(|p| p.into_inner()) = Some(CatchUpFailure::protocol(
                extension_id.clone(),
                CatchUpError::Overflow { extension_id },
            ));
            return;
        };
        if let Err(fault) = record_fixture_event_metadata(
            instance,
            ExtensionProcessGeneration::new(1),
            sequence,
            &event,
        ) {
            *failure.lock().unwrap_or_else(|p| p.into_inner()) = Some(CatchUpFailure::delivery(
                ExtensionId::new(&instance.manifest().name),
                &fault,
            ));
            return;
        }
    }
    match instance.deliver_event(event) {
        Ok(()) => match processed.checked_add(1) {
            Some(count) => *processed = count,
            None => {
                let extension_id = ExtensionId::new(&instance.manifest().name);
                *failure.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(CatchUpFailure::protocol(
                        extension_id.clone(),
                        CatchUpError::Overflow { extension_id },
                    ));
            }
        },
        Err(fault) => {
            *failure.lock().unwrap_or_else(|p| p.into_inner()) = Some(CatchUpFailure::delivery(
                ExtensionId::new(&instance.manifest().name),
                &fault,
            ))
        }
    }
}

fn drain(
    instance: &mut dyn ExtensionInstance,
    subscriptions: &[String],
    pending: &mut VecDeque<CommittedFileEvent>,
    failure: &Mutex<Option<CatchUpFailure>>,
    processed: &mut u64,
    cancelled: &AtomicBool,
) {
    while let Some(event) = pending.pop_front() {
        if cancelled.load(Ordering::Acquire) {
            let extension_id = ExtensionId::new(&instance.manifest().name);
            *failure.lock().unwrap_or_else(|p| p.into_inner()) = Some(CatchUpFailure::protocol(
                extension_id.clone(),
                CatchUpError::Cancelled { extension_id },
            ));
            break;
        }
        deliver(
            instance,
            subscriptions,
            wire_event(event),
            failure,
            processed,
        );
    }
}

impl ExtensionInstance for OrderedExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn initialized_contract_source(&self) -> Option<(ExtensionManifest, InitResult)> {
        self.contract_source.clone().or_else(|| {
            self.instance
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .initialized_contract_source()
        })
    }
    fn call_tool(
        &mut self,
        name: &str,
        params: Value,
        cancellation: &dyn crate::domain::CancellationSignal,
    ) -> Result<Value, ExtensionCallError> {
        self.delivery.wait_for_call_barrier(cancellation)?;
        let failure = self
            .delivery
            .failure
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        match failure {
            Some(failure) => Err(ExtensionCallError::Fault(failure.wire_fault())),
            None => {
                lock_for_call(&self.instance, cancellation)?.call_tool(name, params, cancellation)
            }
        }
    }
    fn deliver_event(&mut self, event: Event) -> Result<(), ExtensionFault> {
        let (sender, receiver) = mpsc::channel();
        self.delivery
            .sender
            .send(Command::Event(event, sender))
            .map_err(|_| protocol_failure())?;
        receiver.recv().unwrap_or_else(|_| Err(protocol_failure()))
    }
    fn shutdown(&mut self) {
        if self.delivery.transferred.load(Ordering::Acquire) {
            self.instance
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .shutdown();
            self.worker.take();
            return;
        }
        self.delivery.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn acknowledge_closed(command: Command, extension_id: &ExtensionId) {
    let failure = CatchUpFailure::protocol(
        extension_id.clone(),
        CatchUpError::BarrierClosed {
            extension_id: extension_id.clone(),
        },
    );
    match command {
        Command::BeginReload { ack, .. }
        | Command::CatchUp { ack, .. }
        | Command::Activate { ack, .. }
        | Command::AbortReload { ack, .. } => {
            let _ = ack.send(Err(failure));
        }
        _ => {}
    }
}

fn map_reload_error(extension_id: &ExtensionId, error: ReloadCatchUpError) -> CatchUpFailure {
    let error = match error {
        ReloadCatchUpError::AlreadyArmed => CatchUpError::DuplicateEpoch {
            extension_id: extension_id.clone(),
        },
        ReloadCatchUpError::CapacityExceeded => CatchUpError::Overflow {
            extension_id: extension_id.clone(),
        },
        ReloadCatchUpError::GenerationMismatch => CatchUpError::FenceMismatch {
            extension_id: extension_id.clone(),
        },
        ReloadCatchUpError::Cancelled => CatchUpError::Cancelled {
            extension_id: extension_id.clone(),
        },
    };
    CatchUpFailure::protocol(extension_id.clone(), error)
}

fn subscribed(subscriptions: &[String], event: &CommittedFileEvent) -> bool {
    let method = match event {
        CommittedFileEvent::Indexed { .. } => "event/fileIndexed",
        CommittedFileEvent::Changed { .. } => "event/fileChanged",
        CommittedFileEvent::Deleted { .. } => "event/fileDeleted",
    };
    subscriptions
        .iter()
        .any(|subscription| subscription == method)
}

struct CandidateDeliveryMetadata<'a> {
    generation: ExtensionProcessGeneration,
    sequence: &'a AtomicU64,
}

fn replay_candidate(
    extension_id: &ExtensionId,
    candidate: &Arc<Mutex<Box<dyn ExtensionInstance>>>,
    metadata: CandidateDeliveryMetadata<'_>,
    subscriptions: &[String],
    snapshot: Vec<SnapshotEntry>,
    batches: Vec<CommittedEventBatch>,
    cancelled: &AtomicBool,
) -> Result<(), CatchUpFailure> {
    for event in snapshot
        .into_iter()
        .map(|entry| Event::FileIndexed {
            file_id: entry.file_id.index() as u64,
            path: entry.path.as_str().to_owned(),
        })
        .chain(
            batches
                .into_iter()
                .flat_map(|batch| batch.events)
                .map(wire_event),
        )
    {
        if cancelled.load(Ordering::Acquire) {
            return Err(map_reload_error(
                extension_id,
                ReloadCatchUpError::Cancelled,
            ));
        }
        let method = match &event {
            Event::FileIndexed { .. } => "event/fileIndexed",
            Event::FileChanged { .. } => "event/fileChanged",
            Event::FileDeleted { .. } => "event/fileDeleted",
        };
        if !subscriptions
            .iter()
            .any(|subscription| subscription == method)
        {
            continue;
        }
        let sequence = metadata.sequence.fetch_add(1, Ordering::Relaxed) + 1;
        let mut candidate = candidate
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        record_fixture_event_metadata(&**candidate, metadata.generation, sequence, &event)
            .and_then(|()| candidate.deliver_event(event))
            .map_err(|fault| CatchUpFailure::delivery(extension_id.clone(), &fault))?;
    }
    Ok(())
}

#[cfg(feature = "startup-test-hooks")]
fn record_fixture_event_metadata(
    instance: &dyn ExtensionInstance,
    generation: ExtensionProcessGeneration,
    sequence: u64,
    event: &Event,
) -> Result<(), ExtensionFault> {
    let manifest = instance.manifest();
    if manifest.name != "test_helper" {
        return Ok(());
    }
    let Some(control_id) = manifest
        .command
        .windows(2)
        .find_map(|pair| (pair[0] == "--control-id").then_some(pair[1].as_str()))
    else {
        return Ok(());
    };
    let Some(control_root) = std::env::var_os("TOWER_TEST_HELPER_CONTROL_DIR") else {
        return Ok(());
    };
    let control_dir = std::path::PathBuf::from(control_root).join(control_id);
    let staged = control_dir.join(format!(".event_delivery.{sequence}.tmp"));
    let published = control_dir.join("event_delivery.json");
    let kind = match event {
        Event::FileIndexed { .. } => "event/fileIndexed",
        Event::FileChanged { .. } => "event/fileChanged",
        Event::FileDeleted { .. } => "event/fileDeleted",
    };
    let payload = serde_json::json!({
        "generation": generation.get(),
        "sequence": sequence,
        "kind": kind,
    });
    std::fs::write(&staged, payload.to_string())
        .and_then(|()| std::fs::rename(&staged, &published))
        .map_err(|_| ExtensionFault::ProtocolError {
            message: "fixture event metadata publication failed".to_owned(),
        })
}

#[cfg(not(feature = "startup-test-hooks"))]
fn record_fixture_event_metadata(
    _instance: &dyn ExtensionInstance,
    _generation: ExtensionProcessGeneration,
    _sequence: u64,
    _event: &Event,
) -> Result<(), ExtensionFault> {
    Ok(())
}

impl Drop for OrderedExtension {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::adapters::mcp::native_tools::{EngineState, NativeToolRegistry};
    use crate::adapters::mcp::registry::ToolRegistry;
    use crate::adapters::{InMemoryFs, InMemoryStorage};
    use crate::application::extension_reload::{
        ExtensionContract, PreparedReloadCandidate, ReloadBounds, ReloadCandidatePort, ReloadClock,
        ReloadCoordinator, ReloadEventPort, ReloadFenceToken, ReloadReason, ReloadRequest,
        ReloadStatus, ReloadTarget, ReloadTargetPort, ReloadTargetState,
    };
    use crate::domain::extension_host::{ExtensionBuildId, ExtensionGeneration, ExtensionRegistry};
    use crate::domain::index::InvertedIndex;
    use crate::domain::{ExtensionId, FileId, ProjectWorkspace, RelativePath};
    use crate::ports::ExtensionHostPort;
    use extension_protocol::{InitResult, ReloadPolicy, ToolDecl};
    use serde_json::json;
    use std::sync::RwLock;
    use std::time::{Duration, Instant};

    pub(crate) struct Recorder {
        manifest: ExtensionManifest,
        events: Vec<Event>,
        released: bool,
        fail_delivery: bool,
    }
    impl Recorder {
        pub(crate) fn new(fail_delivery: bool) -> Self {
            Self {
                manifest: ExtensionManifest {
                    name: "recorder".into(),
                    version: "0.1.0".into(),
                    command: vec!["unused".into()],
                    activation: extension_protocol::Activation::Eager,
                    tools: Vec::new(),
                    events: extension_protocol::manifest::EventsSection {
                        subscribe: vec![
                            "event/fileIndexed".into(),
                            "event/fileChanged".into(),
                            "event/fileDeleted".into(),
                        ],
                    },
                    capabilities: extension_protocol::manifest::CapabilitiesSection::default(),
                    reload: extension_protocol::ReloadPolicy::Unsupported,
                },
                events: Vec::new(),
                released: false,
                fail_delivery,
            }
        }
    }
    impl ExtensionInstance for Recorder {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }
        fn call_tool(
            &mut self,
            name: &str,
            _: Value,
            _: &dyn crate::domain::CancellationSignal,
        ) -> Result<Value, ExtensionCallError> {
            match name {
                "release" => {
                    self.released = true;
                    Ok(json!({"released":true}))
                }
                "fence" => Ok(json!({"ready": self.released, "count": self.events.len()})),
                _ => Ok(serde_json::to_value(&self.events).unwrap()),
            }
        }
        fn deliver_event(&mut self, event: Event) -> Result<(), ExtensionFault> {
            if self.fail_delivery {
                return Err(ExtensionFault::Crashed { code: Some(17) });
            }
            self.events.push(event);
            Ok(())
        }
        fn shutdown(&mut self) {}
    }
    fn changed(path: &str) -> CommittedFileEvent {
        CommittedFileEvent::Changed {
            file_id: FileId::new_for_testing(0, 0),
            path: RelativePath::new(path),
        }
    }

    fn deleted(path: &str) -> CommittedFileEvent {
        CommittedFileEvent::Deleted {
            path: RelativePath::new(path),
        }
    }

    fn recorder_with_subscriptions(subscriptions: &[&str]) -> Recorder {
        let mut recorder = Recorder::new(false);
        recorder.manifest.events.subscribe = subscriptions
            .iter()
            .map(|subscription| (*subscription).to_owned())
            .collect();
        recorder
    }

    fn receive_reload_ack(ack: ReloadDeliveryAck) -> Result<(), CatchUpFailure> {
        ack.recv_timeout(Duration::from_secs(2))
            .expect("reload delivery acknowledgement")
    }

    fn candidate_events(
        candidate: &Arc<Mutex<Box<dyn ExtensionInstance>>>,
    ) -> Vec<serde_json::Value> {
        candidate
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .call_tool("query", json!({}), &crate::domain::NeverCancelled)
            .expect("query candidate events")
            .as_array()
            .expect("candidate query returns an event array")
            .clone()
    }

    #[test]
    fn ordered_call_cancels_while_fifo_is_blocked_then_accepts_the_next_call() {
        struct Signal {
            waiting: mpsc::Sender<()>,
            cancelled: AtomicBool,
        }
        impl crate::domain::CancellationSignal for Signal {
            fn is_cancelled(&self) -> bool {
                let _ = self.waiting.send(());
                self.cancelled.load(Ordering::Acquire)
            }
        }
        let publisher = Arc::new(CommittedEventPublisher::new(21));
        let gate = publisher.commit_lock();
        let (mut ordered, _delivery) = OrderedExtension::spawn(
            Box::new(Recorder::new(false)),
            Arc::clone(&publisher),
            Vec::new(),
            false,
        )
        .unwrap();
        let (waiting, observed) = mpsc::channel();
        let signal = Arc::new(Signal {
            waiting,
            cancelled: AtomicBool::new(false),
        });
        let caller = Arc::clone(&signal);
        let (tx, rx) = mpsc::channel();
        let call = std::thread::spawn(move || {
            let result = ordered.call_tool("release", Value::Null, &*caller);
            let _ = tx.send(result);
            ordered
        });
        observed.recv_timeout(Duration::from_secs(2)).unwrap();
        signal.cancelled.store(true, Ordering::Release);
        let result = rx.recv_timeout(Duration::from_secs(2));
        drop(gate);
        let mut ordered = call.join().unwrap();
        assert_eq!(result.unwrap(), Err(ExtensionCallError::Cancelled));
        let next = ordered
            .call_tool("fence", Value::Null, &crate::domain::NeverCancelled)
            .unwrap();
        assert_eq!(next["ready"], false);
    }

    #[test]
    fn reload_delivery_buffers_only_relevant_post_cut_events() {
        let publisher = Arc::new(CommittedEventPublisher::new(21));
        let (mut active, delivery) = {
            let _commit = publisher.commit_lock();
            let (active, delivery) = OrderedExtension::spawn(
                Box::new(recorder_with_subscriptions(&["event/fileChanged"])),
                Arc::clone(&publisher),
                Vec::new(),
                false,
            )
            .unwrap();
            publisher
                .subscribe(ExtensionId::new("recorder"), Arc::clone(&delivery))
                .unwrap();
            (active, delivery)
        };
        {
            let _commit = publisher.commit_lock();
            publisher
                .commit_events(vec![changed("before-cut.rs")])
                .unwrap();
        }
        assert_eq!(
            active
                .call_tool("fence", json!({}), &crate::domain::NeverCancelled)
                .unwrap()["count"],
            1
        );

        let cut = publisher.capture_cut().unwrap();
        let generation = ExtensionProcessGeneration::new(2);
        receive_reload_ack(delivery.begin_reload(
            generation,
            vec![SnapshotEntry {
                file_id: FileId::new_for_testing(7, 1),
                path: RelativePath::new("snapshot.rs"),
            }],
            cut,
            NonZeroUsize::new(1).unwrap(),
        ))
        .unwrap();
        {
            let _commit = publisher.commit_lock();
            publisher
                .commit_events(vec![changed("after-cut.rs"), deleted("ignored.rs")])
                .unwrap();
        }
        let candidate: Arc<Mutex<Box<dyn ExtensionInstance>>> =
            Arc::new(Mutex::new(Box::new(recorder_with_subscriptions(&[
                "event/fileIndexed",
                "event/fileChanged",
            ]))));
        receive_reload_ack(delivery.catch_up_reload(generation, Arc::clone(&candidate))).unwrap();

        assert_eq!(
            candidate_events(&candidate),
            vec![
                json!({"type":"FileIndexed","file_id":7,"path":"snapshot.rs"}),
                json!({"type":"FileChanged","file_id":0,"path":"after-cut.rs"}),
            ],
            "the candidate receives the authoritative snapshot followed only by the relevant post-cut suffix"
        );
        assert_eq!(
            active
                .call_tool("query", json!({}), &crate::domain::NeverCancelled)
                .unwrap()
                .as_array(),
            Some(&vec![
                json!({"type":"FileChanged","file_id":0,"path":"before-cut.rs"}),
                json!({"type":"FileChanged","file_id":0,"path":"after-cut.rs"}),
            ]),
            "the live route retains its pre-cut history and continues receiving the suffix while reload is armed"
        );
        active.shutdown();
    }

    #[test]
    fn reload_delivery_overflow_aborts_without_stopping_active_delivery() {
        let publisher = Arc::new(CommittedEventPublisher::new(22));
        let (mut active, delivery) = {
            let _commit = publisher.commit_lock();
            let (active, delivery) = OrderedExtension::spawn(
                Box::new(Recorder::new(false)),
                Arc::clone(&publisher),
                Vec::new(),
                false,
            )
            .unwrap();
            publisher
                .subscribe(ExtensionId::new("recorder"), Arc::clone(&delivery))
                .unwrap();
            (active, delivery)
        };
        let generation = ExtensionProcessGeneration::new(2);
        receive_reload_ack(delivery.begin_reload(
            generation,
            Vec::new(),
            publisher.capture_cut().unwrap(),
            NonZeroUsize::new(1).unwrap(),
        ))
        .unwrap();
        {
            let _commit = publisher.commit_lock();
            publisher
                .commit_events(vec![changed("one.rs"), changed("two.rs")])
                .unwrap();
        }
        let candidate: Arc<Mutex<Box<dyn ExtensionInstance>>> =
            Arc::new(Mutex::new(Box::new(Recorder::new(false))));
        let failure =
            receive_reload_ack(delivery.catch_up_reload(generation, Arc::clone(&candidate)))
                .unwrap_err();
        assert_eq!(
            failure,
            CatchUpFailure::protocol(
                ExtensionId::new("recorder"),
                CatchUpError::Overflow {
                    extension_id: ExtensionId::new("recorder")
                }
            )
        );

        {
            let _commit = publisher.commit_lock();
            publisher
                .commit_events(vec![changed("active-still-live.rs")])
                .unwrap();
        }
        assert_eq!(
            active
                .call_tool("query", json!({}), &crate::domain::NeverCancelled)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            3
        );
        assert!(candidate_events(&candidate).is_empty());
        active.shutdown();
    }

    struct DeliveryTarget {
        slot: Arc<crate::domain::extension_host::ExtensionSlot>,
        contract: ExtensionContract,
        build_id: ExtensionBuildId,
    }

    impl ReloadTargetPort for DeliveryTarget {
        fn inspect(&self, extension_id: &ExtensionId) -> ReloadTargetState {
            if extension_id != &self.contract.extension_id {
                return ReloadTargetState::Unknown;
            }
            ReloadTargetState::Running(ReloadTarget {
                slot: Arc::clone(&self.slot),
                contract: self.contract.clone(),
                build_id: self.build_id.clone(),
                generation: ExtensionProcessGeneration::new(1),
                state_owned: false,
            })
        }
    }

    struct DeliveryCandidate {
        manifest: ExtensionManifest,
        initialized: InitResult,
        build_id: ExtensionBuildId,
        generation: ExtensionProcessGeneration,
        owned: Mutex<Option<ExtensionGeneration>>,
    }

    impl PreparedReloadCandidate for DeliveryCandidate {
        fn contract_source(&self) -> (&ExtensionManifest, &InitResult) {
            (&self.manifest, &self.initialized)
        }

        fn build_id(&self) -> &ExtensionBuildId {
            &self.build_id
        }

        fn generation(&self) -> ExtensionProcessGeneration {
            self.generation
        }

        fn routing_instance(&self) -> Arc<Mutex<Box<dyn ExtensionInstance>>> {
            self.owned
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .as_ref()
                .expect("candidate remains owned before activation")
                .routing_instance()
        }

        fn is_alive(&mut self) -> bool {
            true
        }

        fn into_generation(self: Box<Self>) -> ExtensionGeneration {
            self.owned
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .take()
                .expect("candidate generation commits once")
        }

        fn cleanup(self: Box<Self>, deadline: Instant) -> Result<(), ReloadReason> {
            self.into_generation()
                .shutdown_until(deadline)
                .map_err(|_| ReloadReason::CleanupFailed)
        }
    }

    struct DeliveryCandidates {
        candidate: Mutex<Option<Box<dyn PreparedReloadCandidate>>>,
        retired: Arc<AtomicUsize>,
    }

    impl ReloadCandidatePort for DeliveryCandidates {
        fn prepare(
            &self,
            _extension_id: &ExtensionId,
            _generation: ExtensionProcessGeneration,
            _initialize_deadline: Instant,
            _cancellation: &dyn crate::domain::CancellationSignal,
        ) -> Result<Box<dyn PreparedReloadCandidate>, ReloadReason> {
            self.candidate
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .take()
                .ok_or(ReloadReason::CandidateExited)
        }

        fn retire(
            &self,
            generation: ExtensionGeneration,
            cleanup_deadline: Instant,
        ) -> Result<(), ReloadReason> {
            self.retired.fetch_add(1, Ordering::SeqCst);
            generation
                .shutdown_until(cleanup_deadline)
                .map_err(|_| ReloadReason::CleanupFailed)
        }
    }

    enum ActivationEvidence {
        CancelBeforeCommit(Arc<AtomicBool>),
        DropAckAfterCommit(Arc<crate::domain::extension_host::ExtensionSlot>),
    }

    struct EvidenceDeliveryEvents {
        publisher: Arc<CommittedEventPublisher>,
        delivery: Arc<ExtensionDelivery>,
        candidate_generation: Mutex<Option<ExtensionProcessGeneration>>,
        activation: ActivationEvidence,
    }

    impl ReloadEventPort for EvidenceDeliveryEvents {
        fn begin(
            &self,
            _extension_id: &ExtensionId,
            active_generation: ExtensionProcessGeneration,
            capacity: NonZeroUsize,
        ) -> Result<ReloadFenceToken, ReloadReason> {
            let candidate_generation = ExtensionProcessGeneration::new(
                active_generation
                    .get()
                    .checked_add(1)
                    .ok_or(ReloadReason::ActiveGenerationChanged)?,
            );
            *self
                .candidate_generation
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = Some(candidate_generation);
            let ack = {
                let _commit = self.publisher.commit_lock();
                let cut = self
                    .publisher
                    .capture_cut()
                    .map_err(|_| ReloadReason::DaemonStopping)?;
                self.delivery
                    .begin_reload(candidate_generation, Vec::new(), cut, capacity)
            };
            DeliveryEvents::await_ack(ack)?;
            Ok(ReloadFenceToken::new(1))
        }

        fn catch_up(
            &self,
            _fence: ReloadFenceToken,
            candidate: &dyn PreparedReloadCandidate,
            _deadline: Instant,
            _cancellation: &dyn crate::domain::CancellationSignal,
        ) -> Result<(), ReloadReason> {
            DeliveryEvents::await_ack(
                self.delivery
                    .catch_up_reload(candidate.generation(), candidate.routing_instance()),
            )
        }

        fn activate(
            &self,
            _fence: ReloadFenceToken,
            activation: Arc<ReloadActivation>,
            _cancellation: &dyn crate::domain::CancellationSignal,
        ) -> Result<(), ReloadReason> {
            let generation = self
                .candidate_generation
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .expect("begin records the candidate generation");
            let ack = {
                let _commit = self.publisher.commit_lock();
                self.delivery.activate_reload(activation, generation)
            };
            match &self.activation {
                ActivationEvidence::CancelBeforeCommit(cancelled) => {
                    cancelled.store(true, Ordering::Release);
                    drop(ack);
                    Err(ReloadReason::DaemonStopping)
                }
                ActivationEvidence::DropAckAfterCommit(slot) => {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while slot.current_generation().generation() != generation {
                        assert!(
                            Instant::now() < deadline,
                            "real FIFO did not commit the activation marker"
                        );
                        std::thread::yield_now();
                    }
                    drop(ack);
                    Err(ReloadReason::CandidateCrashed)
                }
            }
        }

        fn abort(&self, _fence: ReloadFenceToken) {
            if matches!(&self.activation, ActivationEvidence::CancelBeforeCommit(_)) {
                self.delivery.resume_activation_commit();
            }
            if let Some(generation) = *self
                .candidate_generation
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
            {
                let _ = DeliveryEvents::await_ack(self.delivery.abort_reload(generation));
            }
        }
    }

    struct TestCancellation(Arc<AtomicBool>);

    impl crate::domain::CancellationSignal for TestCancellation {
        fn is_cancelled(&self) -> bool {
            self.0.load(Ordering::Acquire)
        }
    }

    struct DeliveryEvents {
        publisher: Arc<CommittedEventPublisher>,
        delivery: Arc<ExtensionDelivery>,
        snapshot: Vec<SnapshotEntry>,
        suffix: Mutex<Option<Vec<CommittedFileEvent>>>,
        candidate_generation: Mutex<Option<ExtensionProcessGeneration>>,
    }

    impl DeliveryEvents {
        fn map_failure(failure: CatchUpFailure) -> ReloadReason {
            match failure.error {
                CatchUpError::Overflow { .. } => ReloadReason::EventBufferOverflow,
                CatchUpError::Cancelled { .. } => ReloadReason::DaemonStopping,
                _ => ReloadReason::CandidateCrashed,
            }
        }

        fn await_ack(ack: ReloadDeliveryAck) -> Result<(), ReloadReason> {
            receive_reload_ack(ack).map_err(Self::map_failure)
        }
    }

    impl ReloadEventPort for DeliveryEvents {
        fn begin(
            &self,
            _extension_id: &ExtensionId,
            active_generation: ExtensionProcessGeneration,
            capacity: NonZeroUsize,
        ) -> Result<ReloadFenceToken, ReloadReason> {
            let candidate_generation = ExtensionProcessGeneration::new(
                active_generation
                    .get()
                    .checked_add(1)
                    .ok_or(ReloadReason::ActiveGenerationChanged)?,
            );
            *self
                .candidate_generation
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = Some(candidate_generation);
            let ack = {
                let _commit = self.publisher.commit_lock();
                let cut = self
                    .publisher
                    .capture_cut()
                    .map_err(|_| ReloadReason::DaemonStopping)?;
                self.delivery.begin_reload(
                    candidate_generation,
                    self.snapshot.clone(),
                    cut,
                    capacity,
                )
            };
            Self::await_ack(ack)?;
            Ok(ReloadFenceToken::new(1))
        }

        fn catch_up(
            &self,
            _fence: ReloadFenceToken,
            candidate: &dyn PreparedReloadCandidate,
            _deadline: Instant,
            _cancellation: &dyn crate::domain::CancellationSignal,
        ) -> Result<(), ReloadReason> {
            if let Some(events) = self
                .suffix
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .take()
            {
                let _commit = self.publisher.commit_lock();
                self.publisher
                    .commit_events(events)
                    .map_err(|_| ReloadReason::DaemonStopping)?;
            }
            Self::await_ack(
                self.delivery
                    .catch_up_reload(candidate.generation(), candidate.routing_instance()),
            )
        }

        fn activate(
            &self,
            _fence: ReloadFenceToken,
            activation: Arc<ReloadActivation>,
            _cancellation: &dyn crate::domain::CancellationSignal,
        ) -> Result<(), ReloadReason> {
            let generation = self
                .candidate_generation
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .expect("reload begin records candidate generation");
            let ack = {
                let _commit = self.publisher.commit_lock();
                self.delivery.activate_reload(activation, generation)
            };
            Self::await_ack(ack)
        }

        fn abort(&self, _fence: ReloadFenceToken) {
            if let Some(generation) = *self
                .candidate_generation
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
            {
                let _ = Self::await_ack(self.delivery.abort_reload(generation));
            }
        }
    }

    struct DeliveryClock;

    impl ReloadClock for DeliveryClock {
        fn now(&self) -> Instant {
            Instant::now()
        }

        fn remaining(&self, deadline: Instant) -> Duration {
            deadline.saturating_duration_since(Instant::now())
        }
    }

    fn reload_manifest() -> (ExtensionManifest, InitResult) {
        let mut recorder = Recorder::new(false);
        recorder.manifest.reload = ReloadPolicy::Stateless;
        recorder.manifest.tools = vec![ToolDecl {
            name: "query".to_owned(),
            description: "inspect delivered events".to_owned(),
            schema_json: "{}".to_owned(),
        }];
        let initialized = InitResult {
            tools: recorder.manifest.tools.clone(),
            events: recorder.manifest.events.subscribe.clone(),
            capabilities: Vec::new(),
        };
        (recorder.manifest, initialized)
    }

    fn evidence_coordinator(
        publisher_generation: u64,
        activation: impl FnOnce(Arc<crate::domain::extension_host::ExtensionSlot>) -> ActivationEvidence,
    ) -> (
        ExtensionRegistry,
        Arc<ReloadCoordinator>,
        Arc<DeliveryCandidates>,
        Arc<ExtensionDelivery>,
        Arc<crate::domain::extension_host::ExtensionSlot>,
    ) {
        let publisher = Arc::new(CommittedEventPublisher::new(publisher_generation));
        let (manifest, initialized) = reload_manifest();
        let (active, delivery) = {
            let _commit = publisher.commit_lock();
            let (active, delivery) = OrderedExtension::spawn(
                Box::new(Recorder {
                    manifest: manifest.clone(),
                    events: Vec::new(),
                    released: false,
                    fail_delivery: false,
                }),
                Arc::clone(&publisher),
                Vec::new(),
                false,
            )
            .unwrap();
            publisher
                .subscribe(ExtensionId::new("recorder"), Arc::clone(&delivery))
                .unwrap();
            (active, delivery)
        };
        let active_build = ExtensionBuildId::from_digest([1; 32]);
        let mut registry = ExtensionRegistry::new();
        registry
            .register_generation(ExtensionGeneration::new(
                active,
                active_build.clone(),
                ExtensionProcessGeneration::new(1),
            ))
            .unwrap();
        let slot = registry
            .extension_slot(&ExtensionId::new("recorder"))
            .expect("generation-backed extension has a slot");
        let contract = ExtensionContract::from_initialized(&manifest, &initialized).unwrap();
        let candidate = DeliveryCandidate {
            manifest,
            initialized,
            build_id: ExtensionBuildId::from_digest([2; 32]),
            generation: ExtensionProcessGeneration::new(2),
            owned: Mutex::new(Some(ExtensionGeneration::new(
                Box::new(Recorder::new(false)),
                ExtensionBuildId::from_digest([2; 32]),
                ExtensionProcessGeneration::new(2),
            ))),
        };
        let candidates = Arc::new(DeliveryCandidates {
            candidate: Mutex::new(Some(Box::new(candidate))),
            retired: Arc::new(AtomicUsize::new(0)),
        });
        let events = Arc::new(EvidenceDeliveryEvents {
            publisher,
            delivery: Arc::clone(&delivery),
            candidate_generation: Mutex::new(None),
            activation: activation(Arc::clone(&slot)),
        });
        let coordinator = Arc::new(ReloadCoordinator::new(
            Arc::new(DeliveryTarget {
                slot: Arc::clone(&slot),
                contract,
                build_id: active_build,
            }),
            Arc::clone(&candidates) as Arc<dyn ReloadCandidatePort>,
            events,
            Arc::new(DeliveryClock),
            Some(ReloadBounds {
                operation: Duration::from_secs(5),
                initialize: Duration::from_secs(2),
                drain: Duration::from_secs(2),
                event_buffer_capacity: NonZeroUsize::new(8).unwrap(),
            }),
        ));
        (registry, coordinator, candidates, delivery, slot)
    }

    #[test]
    fn reload_delivery_activation_drains_snapshot_and_suffix_before_switch() {
        let publisher = Arc::new(CommittedEventPublisher::new(23));
        let (manifest, initialized) = reload_manifest();
        let (active, delivery) = {
            let _commit = publisher.commit_lock();
            let (active, delivery) = OrderedExtension::spawn(
                Box::new(Recorder {
                    manifest: manifest.clone(),
                    events: Vec::new(),
                    released: false,
                    fail_delivery: false,
                }),
                Arc::clone(&publisher),
                Vec::new(),
                false,
            )
            .unwrap();
            publisher
                .subscribe(ExtensionId::new("recorder"), Arc::clone(&delivery))
                .unwrap();
            (active, delivery)
        };
        let active_build = ExtensionBuildId::from_digest([1; 32]);
        let mut registry = ExtensionRegistry::new();
        registry
            .register_generation(ExtensionGeneration::new(
                active,
                active_build.clone(),
                ExtensionProcessGeneration::new(1),
            ))
            .unwrap();
        let slot = registry
            .extension_slot(&ExtensionId::new("recorder"))
            .expect("generation-backed extension has a slot");
        let contract = ExtensionContract::from_initialized(&manifest, &initialized).unwrap();
        let candidate_generation = ExtensionGeneration::new(
            Box::new(Recorder {
                manifest: manifest.clone(),
                events: Vec::new(),
                released: false,
                fail_delivery: false,
            }),
            ExtensionBuildId::from_digest([2; 32]),
            ExtensionProcessGeneration::new(2),
        );
        let candidate = DeliveryCandidate {
            manifest,
            initialized,
            build_id: ExtensionBuildId::from_digest([2; 32]),
            generation: ExtensionProcessGeneration::new(2),
            owned: Mutex::new(Some(candidate_generation)),
        };
        let events = Arc::new(DeliveryEvents {
            publisher: Arc::clone(&publisher),
            delivery,
            snapshot: vec![SnapshotEntry {
                file_id: FileId::new_for_testing(4, 1),
                path: RelativePath::new("snapshot.rs"),
            }],
            suffix: Mutex::new(Some(vec![changed("suffix.rs")])),
            candidate_generation: Mutex::new(None),
        });
        let coordinator = ReloadCoordinator::new(
            Arc::new(DeliveryTarget {
                slot,
                contract,
                build_id: active_build,
            }),
            Arc::new(DeliveryCandidates {
                candidate: Mutex::new(Some(Box::new(candidate))),
                retired: Arc::new(AtomicUsize::new(0)),
            }),
            events,
            Arc::new(DeliveryClock),
            Some(ReloadBounds {
                operation: Duration::from_secs(5),
                initialize: Duration::from_secs(2),
                drain: Duration::from_secs(2),
                event_buffer_capacity: NonZeroUsize::new(8).unwrap(),
            }),
        );

        let result = coordinator
            .reload(
                &ReloadRequest {
                    extension_id: ExtensionId::new("recorder"),
                },
                &crate::domain::NeverCancelled,
            )
            .unwrap();
        assert_eq!(result.status, ReloadStatus::Activated);
        assert_eq!(
            result.active_generation,
            Some(ExtensionProcessGeneration::new(2))
        );
        {
            let _commit = publisher.commit_lock();
            publisher
                .commit_events(vec![deleted("after-activation.rs")])
                .unwrap();
        }
        let routed = registry
            .invoke_extension(
                &ExtensionId::new("recorder"),
                "query",
                json!({}),
                &crate::domain::NeverCancelled,
            )
            .unwrap();
        assert_eq!(
            routed,
            json!([
                {"type":"FileIndexed","file_id":4,"path":"snapshot.rs"},
                {"type":"FileChanged","file_id":0,"path":"suffix.rs"},
                {"type":"FileDeleted","path":"after-activation.rs"}
            ])
        );
    }

    #[test]
    fn ordered_extension_exposes_contract_after_lazy_initialization() {
        struct LazyContractRecorder {
            manifest: ExtensionManifest,
            initialized: InitResult,
            contract_ready: bool,
        }

        impl ExtensionInstance for LazyContractRecorder {
            fn manifest(&self) -> &ExtensionManifest {
                &self.manifest
            }

            fn initialized_contract_source(&self) -> Option<(ExtensionManifest, InitResult)> {
                self.contract_ready
                    .then(|| (self.manifest.clone(), self.initialized.clone()))
            }

            fn call_tool(
                &mut self,
                _name: &str,
                _params: Value,
                _cancellation: &dyn crate::domain::CancellationSignal,
            ) -> Result<Value, ExtensionCallError> {
                self.contract_ready = true;
                Ok(Value::Null)
            }

            fn deliver_event(&mut self, _event: Event) -> Result<(), ExtensionFault> {
                Ok(())
            }

            fn shutdown(&mut self) {}
        }

        let publisher = Arc::new(CommittedEventPublisher::new(27));
        let (manifest, initialized) = reload_manifest();
        let (mut ordered, _delivery) = {
            let _commit = publisher.commit_lock();
            OrderedExtension::spawn(
                Box::new(LazyContractRecorder {
                    manifest: manifest.clone(),
                    initialized: initialized.clone(),
                    contract_ready: false,
                }),
                Arc::clone(&publisher),
                Vec::new(),
                false,
            )
            .unwrap()
        };

        assert_eq!(ordered.initialized_contract_source(), None);
        ordered
            .call_tool("initialize", Value::Null, &crate::domain::NeverCancelled)
            .unwrap();
        assert_eq!(
            ordered.initialized_contract_source(),
            Some((manifest, initialized))
        );
    }

    #[test]
    fn reload_delivery_real_fifo_rejects_cancelled_ticket_and_retires_after_closed_ack() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (registry, coordinator, candidates, delivery, _) = evidence_coordinator(25, {
            let cancelled = Arc::clone(&cancelled);
            move |_| ActivationEvidence::CancelBeforeCommit(cancelled)
        });
        delivery.pause_activation_commit();
        assert_eq!(
            coordinator.reload(
                &ReloadRequest {
                    extension_id: ExtensionId::new("recorder"),
                },
                &TestCancellation(Arc::clone(&cancelled)),
            ),
            Err(crate::application::extension_reload::ReloadError::Cancelled)
        );
        let routed = registry
            .invoke_extension(
                &ExtensionId::new("recorder"),
                "query",
                json!({}),
                &crate::domain::NeverCancelled,
            )
            .unwrap();
        assert_eq!(routed, json!([]), "a cancelled ticket cannot commit");
        assert_eq!(candidates.retired.load(Ordering::SeqCst), 0);

        let (registry, coordinator, candidates, delivery, _) =
            evidence_coordinator(26, ActivationEvidence::DropAckAfterCommit);
        delivery.pause_activation_ack();
        let result = coordinator
            .reload(
                &ReloadRequest {
                    extension_id: ExtensionId::new("recorder"),
                },
                &crate::domain::NeverCancelled,
            )
            .expect("a committed marker survives loss of its acknowledgement");
        assert_eq!(result.status, ReloadStatus::Activated);
        assert_eq!(candidates.retired.load(Ordering::SeqCst), 1);
        assert_eq!(
            registry
                .extension_slot(&ExtensionId::new("recorder"))
                .unwrap()
                .current_generation()
                .generation(),
            ExtensionProcessGeneration::new(2)
        );
        delivery.resume_activation_ack();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !delivery.activation_ack_was_closed() {
            assert!(
                Instant::now() < deadline,
                "worker did not observe the closed post-commit acknowledgement"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn reload_delivery_abort_and_cancellation_remove_candidate_state() {
        let publisher = Arc::new(CommittedEventPublisher::new(24));
        let (mut active, delivery) = {
            let _commit = publisher.commit_lock();
            let (active, delivery) = OrderedExtension::spawn(
                Box::new(Recorder::new(false)),
                Arc::clone(&publisher),
                Vec::new(),
                false,
            )
            .unwrap();
            publisher
                .subscribe(ExtensionId::new("recorder"), Arc::clone(&delivery))
                .unwrap();
            (active, delivery)
        };
        let generation = ExtensionProcessGeneration::new(2);
        let cut = publisher.capture_cut().unwrap();
        receive_reload_ack(delivery.begin_reload(
            generation,
            Vec::new(),
            cut,
            NonZeroUsize::new(2).unwrap(),
        ))
        .unwrap();
        let duplicate = receive_reload_ack(delivery.begin_reload(
            generation,
            Vec::new(),
            cut,
            NonZeroUsize::new(2).unwrap(),
        ))
        .expect_err("a second arm preserves the typed duplicate failure");
        assert_eq!(
            duplicate,
            CatchUpFailure::protocol(
                ExtensionId::new("recorder"),
                CatchUpError::DuplicateEpoch {
                    extension_id: ExtensionId::new("recorder")
                }
            )
        );
        let wrong_generation: Arc<Mutex<Box<dyn ExtensionInstance>>> =
            Arc::new(Mutex::new(Box::new(Recorder::new(false))));
        let mismatch = receive_reload_ack(
            delivery.catch_up_reload(ExtensionProcessGeneration::new(3), wrong_generation),
        )
        .expect_err("candidate generation mismatch remains typed");
        assert_eq!(
            mismatch,
            CatchUpFailure::protocol(
                ExtensionId::new("recorder"),
                CatchUpError::FenceMismatch {
                    extension_id: ExtensionId::new("recorder")
                }
            )
        );
        receive_reload_ack(delivery.abort_reload(generation)).unwrap();
        {
            let _commit = publisher.commit_lock();
            publisher
                .commit_events(vec![changed("old-route-remains.rs")])
                .unwrap();
        }
        assert_eq!(
            active
                .call_tool("query", json!({}), &crate::domain::NeverCancelled)
                .unwrap(),
            json!([{"type":"FileChanged","file_id":0,"path":"old-route-remains.rs"}]),
            "aborting a candidate must leave the active route intact"
        );
        let aborted_candidate: Arc<Mutex<Box<dyn ExtensionInstance>>> =
            Arc::new(Mutex::new(Box::new(Recorder::new(false))));
        let cancelled = receive_reload_ack(delivery.catch_up_reload(generation, aborted_candidate))
            .expect_err("aborted candidate reports typed cancellation");
        assert_eq!(
            cancelled,
            CatchUpFailure::protocol(
                ExtensionId::new("recorder"),
                CatchUpError::Cancelled {
                    extension_id: ExtensionId::new("recorder")
                }
            )
        );
        receive_reload_ack(delivery.begin_reload(
            generation,
            Vec::new(),
            cut,
            NonZeroUsize::new(2).unwrap(),
        ))
        .expect("aborted candidate state permits a fresh arm");

        delivery.cancel();
        let candidate: Arc<Mutex<Box<dyn ExtensionInstance>>> =
            Arc::new(Mutex::new(Box::new(Recorder::new(false))));
        let failure = receive_reload_ack(delivery.catch_up_reload(generation, candidate))
            .expect_err("worker cancellation is acknowledged as a typed closure");
        assert_eq!(
            failure,
            CatchUpFailure::protocol(
                ExtensionId::new("recorder"),
                CatchUpError::BarrierClosed {
                    extension_id: ExtensionId::new("recorder")
                }
            )
        );
        active.shutdown();
    }

    #[test]
    fn actual_delivery_reports_typed_sequence_closed_cancel_and_duplicate_errors() {
        let publisher = Arc::new(CommittedEventPublisher::new(1));
        let id = ExtensionId::new("recorder");
        assert!(matches!(
            publisher.require_delivery(&id),
            Err(CatchUpError::UnknownExtension { .. })
        ));
        let (mut extension, delivery) = OrderedExtension::spawn(
            Box::new(Recorder::new(false)),
            Arc::clone(&publisher),
            vec![],
            true,
        )
        .unwrap();
        publisher
            .subscribe(id.clone(), Arc::clone(&delivery))
            .unwrap();
        assert!(matches!(
            publisher.subscribe(id.clone(), Arc::clone(&delivery)),
            Err(CatchUpError::DuplicateEpoch { .. })
        ));
        delivery.enqueue(CommittedEventBatch {
            sequence: 9,
            events: vec![changed("out-of-order.rs")],
        });
        let (_, failure) = delivery
            .cut()
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap()
            .unwrap_err();
        assert_eq!(failure.error, CatchUpError::InvalidSequence);
        assert_eq!(failure.extension_id, id);
        let (_, closed) = delivery
            .cut()
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap()
            .unwrap_err();
        assert!(matches!(closed.error, CatchUpError::ClosedEpoch { .. }));
        delivery.cancel();
        let (_, cancelled) = delivery.cut().recv().unwrap().unwrap_err();
        assert!(matches!(cancelled.error, CatchUpError::Cancelled { .. }));
        assert_eq!(
            cancelled.failure_class,
            crate::adapters::daemon::StartupFailureClass::Cancelled
        );
        extension.shutdown();
        publisher.cancel_deliveries();
        assert!(matches!(
            publisher.subscribe(id, delivery),
            Err(CatchUpError::BarrierClosed { .. })
        ));
    }

    #[test]
    fn actual_delivery_queue_overflow_fails_only_its_epoch() {
        let publisher = Arc::new(CommittedEventPublisher::new(1));
        let gate = publisher.commit_lock();
        let (mut extension, delivery) = OrderedExtension::spawn(
            Box::new(Recorder::new(false)),
            Arc::clone(&publisher),
            vec![],
            true,
        )
        .unwrap();
        delivery.enqueue(CommittedEventBatch {
            sequence: 1,
            events: vec![changed("oversized.rs"); MAX_PENDING_EVENTS + 1],
        });
        let cut = delivery.cut();
        drop(gate);
        let (_, failure) = cut
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap()
            .unwrap_err();
        assert!(matches!(failure.error, CatchUpError::Overflow { .. }));
        assert!(
            publisher.reserve_batch(1).is_ok(),
            "one failed subscriber does not close publication"
        );
        extension.shutdown();
    }

    #[test]
    fn real_delivery_owner_preserves_snapshot_cut_pending_controls_and_live_query_order() {
        let publisher = Arc::new(CommittedEventPublisher::new(7));
        let commit = publisher.commit_lock();
        let (mut extension, delivery) = OrderedExtension::spawn(
            Box::new(Recorder::new(false)),
            Arc::clone(&publisher),
            vec![SnapshotEntry {
                file_id: FileId::new_for_testing(0, 0),
                path: RelativePath::new("snapshot.rs"),
            }],
            true,
        )
        .unwrap();
        publisher
            .subscribe(ExtensionId::new("recorder"), Arc::clone(&delivery))
            .unwrap();
        publisher
            .commit_events(vec![changed("before-cut.rs")])
            .unwrap();
        let cut = delivery.cut();
        publisher
            .commit_events(vec![changed("after-cut.rs")])
            .unwrap();
        drop(commit);
        assert_eq!(
            cut.recv_timeout(std::time::Duration::from_secs(2)).unwrap(),
            Ok(2)
        );
        assert_eq!(
            extension
                .call_tool("fence", json!({}), &crate::domain::NeverCancelled)
                .unwrap(),
            json!({"ready":false,"count":2})
        );
        assert_eq!(
            extension
                .call_tool("release", json!({}), &crate::domain::NeverCancelled)
                .unwrap(),
            json!({"released":true})
        );
        assert_eq!(
            extension
                .call_tool("fence", json!({}), &crate::domain::NeverCancelled)
                .unwrap(),
            json!({"ready":true,"count":2})
        );
        {
            let _commit = publisher.commit_lock();
            delivery.activate();
            publisher.commit_events(vec![changed("live.rs")]).unwrap();
        }
        let events = extension
            .call_tool("query", json!({}), &crate::domain::NeverCancelled)
            .unwrap();
        let paths: Vec<_> = events
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["path"].as_str().unwrap())
            .collect();
        assert_eq!(
            paths,
            ["snapshot.rs", "before-cut.rs", "after-cut.rs", "live.rs"]
        );
        extension.shutdown();
    }

    #[test]
    fn actual_native_commits_publish_once_and_cas_failure_publishes_nothing() {
        let publisher = Arc::new(CommittedEventPublisher::new(8));
        let commit = publisher.commit_lock();
        let (mut extension, delivery) = OrderedExtension::spawn(
            Box::new(Recorder::new(false)),
            Arc::clone(&publisher),
            Vec::new(),
            true,
        )
        .unwrap();
        publisher
            .subscribe(ExtensionId::new("recorder"), Arc::clone(&delivery))
            .unwrap();
        drop(commit);
        let mut state = EngineState::new(
            ProjectWorkspace::new(),
            InvertedIndex::new(),
            Box::new(InMemoryStorage::new()),
            Box::new(InMemoryFs::new()),
        );
        state.publication = Some(Arc::clone(&publisher));
        let mut registry = NativeToolRegistry::new(Arc::new(RwLock::new(state)));
        registry
            .call(
                "tower_create_file",
                json!({"path":"mcp.rs","content":"first"}),
                &crate::domain::NeverCancelled,
            )
            .unwrap();
        assert!(
            registry
                .call(
                    "tower_create_file",
                    json!({"path":"mcp.rs","content":"rejected","expected_version":"00".repeat(32)})
                , &crate::domain::NeverCancelled)
                .is_err()
        );
        registry
            .call(
                "tower_edit_range",
                json!({"path":"mcp.rs","start_byte":0,"end_byte":5,"replacement":"second"}),
                &crate::domain::NeverCancelled,
            )
            .unwrap();
        registry
            .call(
                "tower_delete_file",
                json!({"path":"mcp.rs"}),
                &crate::domain::NeverCancelled,
            )
            .unwrap();
        let target = {
            let _commit = publisher.commit_lock();
            delivery.cut()
        };
        assert_eq!(
            target
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
            Ok(3)
        );
        let events = extension
            .call_tool("query", json!({}), &crate::domain::NeverCancelled)
            .unwrap();
        assert_eq!(events.as_array().unwrap().len(), 3);
        assert_eq!(events[2], json!({"type":"FileDeleted","path":"mcp.rs"}));
        extension.shutdown();
    }

    #[test]
    fn completed_live_batches_release_queue_capacity() {
        let publisher = Arc::new(CommittedEventPublisher::new(10));
        let (mut extension, _delivery) = {
            let _commit = publisher.commit_lock();
            let (extension, delivery) = OrderedExtension::spawn(
                Box::new(Recorder::new(false)),
                Arc::clone(&publisher),
                Vec::new(),
                false,
            )
            .unwrap();
            publisher
                .subscribe(ExtensionId::new("recorder"), Arc::clone(&delivery))
                .unwrap();
            (extension, delivery)
        };
        {
            let _commit = publisher.commit_lock();
            publisher
                .commit_events(vec![changed("first.rs"); MAX_PENDING_EVENTS])
                .unwrap();
        }
        assert_eq!(
            extension
                .call_tool("fence", json!({}), &crate::domain::NeverCancelled)
                .unwrap()["count"],
            MAX_PENDING_EVENTS
        );
        {
            let _commit = publisher.commit_lock();
            publisher.commit_events(vec![changed("last.rs")]).unwrap();
        }
        assert_eq!(
            extension
                .call_tool("fence", json!({}), &crate::domain::NeverCancelled)
                .unwrap()["count"],
            MAX_PENDING_EVENTS + 1
        );
        extension.shutdown();
    }

    #[test]
    fn cancellation_joins_bounded_backend_work_and_discards_remaining_replay() {
        struct Delayed {
            recorder: Recorder,
            entered: mpsc::Sender<()>,
            backend_deadline: mpsc::Receiver<()>,
            calls: Arc<AtomicUsize>,
            stopped: Arc<AtomicBool>,
        }
        impl ExtensionInstance for Delayed {
            fn manifest(&self) -> &ExtensionManifest {
                self.recorder.manifest()
            }
            fn call_tool(
                &mut self,
                name: &str,
                params: Value,
                _: &dyn crate::domain::CancellationSignal,
            ) -> Result<Value, ExtensionCallError> {
                self.recorder
                    .call_tool(name, params, &crate::domain::NeverCancelled)
            }
            fn deliver_event(&mut self, _: Event) -> Result<(), ExtensionFault> {
                self.calls.fetch_add(1, Ordering::AcqRel);
                let _ = self.entered.send(());
                // Model a backend that cooperates only at its operation timeout.
                let _ = self
                    .backend_deadline
                    .recv_timeout(std::time::Duration::from_millis(100));
                Ok(())
            }
            fn shutdown(&mut self) {
                self.stopped.store(true, Ordering::Release);
            }
        }
        for live in [false, true] {
            let publisher = Arc::new(CommittedEventPublisher::new(11));
            let (entered_tx, entered_rx) = mpsc::channel();
            let (_backend_tx, backend_rx) = mpsc::channel();
            let calls = Arc::new(AtomicUsize::new(0));
            let stopped = Arc::new(AtomicBool::new(false));
            let (mut extension, delivery) = {
                let _commit = publisher.commit_lock();
                OrderedExtension::spawn(
                    Box::new(Delayed {
                        recorder: Recorder::new(false),
                        entered: entered_tx,
                        backend_deadline: backend_rx,
                        calls: Arc::clone(&calls),
                        stopped: Arc::clone(&stopped),
                    }),
                    Arc::clone(&publisher),
                    if live {
                        vec![]
                    } else {
                        vec![
                            SnapshotEntry {
                                file_id: FileId::new_for_testing(0, 0),
                                path: RelativePath::new("pending.rs")
                            };
                            3
                        ]
                    },
                    !live,
                )
                .unwrap()
            };
            if live {
                delivery.enqueue(CommittedEventBatch {
                    sequence: 1,
                    events: vec![changed("live.rs"); 3],
                });
            }
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            let started = std::time::Instant::now();
            delivery.cancel();
            extension.shutdown();
            assert!(started.elapsed() < std::time::Duration::from_secs(2));
            assert!(
                stopped.load(Ordering::Acquire),
                "shutdown joins the owner before returning"
            );
            assert_eq!(
                calls.load(Ordering::Acquire),
                1,
                "cancellation prevents later replay effects"
            );
        }
    }

    #[test]
    fn delivery_faults_fail_the_epoch_without_claiming_accepted_count() {
        let publisher = Arc::new(CommittedEventPublisher::new(9));
        let commit = publisher.commit_lock();
        let (mut extension, delivery) = OrderedExtension::spawn(
            Box::new(Recorder::new(true)),
            Arc::clone(&publisher),
            Vec::new(),
            true,
        )
        .unwrap();
        publisher
            .subscribe(ExtensionId::new("recorder"), Arc::clone(&delivery))
            .unwrap();
        publisher.commit_events(vec![changed("failed.rs")]).unwrap();
        let target = delivery.cut();
        drop(commit);
        assert_eq!(
            target
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
            Err((
                1,
                CatchUpFailure::delivery(
                    ExtensionId::new("recorder"),
                    &ExtensionFault::Crashed { code: Some(17) }
                )
            ))
        );
        extension.shutdown();
    }
}
