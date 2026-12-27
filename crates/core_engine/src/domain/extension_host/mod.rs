//! Extension host registry — runtime-agnostic, domain-pure (spec 22).
//!
//! # Wireframe
//!
//! ```text
//! trait ExtensionInstance {
//!     manifest()                                     -> &ExtensionManifest
//!     call_tool(name, params) -> Result<Value, ExtensionCallError>
//!     deliver_event(Event)    -> Result<(), ExtensionFault>
//!     shutdown()
//! }
//! ExtensionRegistry : ExtensionHostPort
//!   register(Box<dyn ExtensionInstance>)
//!   on_file_indexed(FileId)  ─┐ fan-out only to instances subscribed to that event kind
//!   on_file_changed(FileId)  ─┘  (per-extension error isolation: one bad ext blocks no others)
//!   invoke(tool, params): route by tool name → owning instance; map fault → caller error
//!   declared_tools() -> Vec<(ExtensionId, ToolDecl)>   (consumed by MCP merge, spec 28)
//!   quarantine: per-ext consecutive-fault counter; ≥ MAX_CONSECUTIVE_FAILURES (=3) ⇒ Quarantined,
//!               stop routing/delivery, return Quarantined to callers   (policy only)
//! No-op when no extension registered (spec 02 OP1 parity).
//! ```
//!
//! # Hexagonal boundary
//!
//! This module imports only `extension_protocol` (pure types, no I/O) and
//! `crate::domain` / `crate::ports`. It deliberately imports no `std::process`,
//! `wasmtime`, `sled`, `std::fs`, or `notify`. The sidecar adapter (spec 23)
//! implements `ExtensionInstance` and is injected via `register`.
//!
//! # Quarantine policy (S1 / AC5)
//!
//! The registry tracks consecutive crash/protocol faults per extension. After
//! [`MAX_CONSECUTIVE_FAILURES`] (= 3) consecutive strikes the extension is marked
//! `Quarantined`. Configured timeouts are expected expiry outcomes and do not add
//! strikes. Subsequent calls and deliveries to a quarantined extension fail
//! immediately without contacting the instance. A success resets the counter.
//!
//! # Interior mutability
//!
//! `ExtensionHostPort` requires `&self` (object-safe) but `ExtensionInstance`
//! methods take `&mut self` (exclusive access for subprocess I/O). The registry
//! wraps each instance in `Mutex<Box<dyn ExtensionInstance>>` so `&self` fan-out
//! can obtain exclusive access per-instance without contending across extensions.
//!
//! Decision: `Mutex` per instance over a single `RwLock` over all instances.
//! Why: the extension host is not a hot path (event fan-out, not per-request).
//!      Per-instance locks mean a slow or blocked extension only stalls itself.
//! Trade-off: `Mutex` adds one word of overhead per instance; negligible.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fmt::Write as _;
use std::num::NonZeroUsize;
use std::sync::{Arc, Condvar, Mutex, TryLockError, Weak};
use std::time::{Duration, Instant};

use extension_protocol::{ExtensionFault, ExtensionManifest, InitResult, ToolDecl};
use serde_json::Value;

use crate::domain::FileId;
use crate::ports::ExtensionHostPort;

// ── Constants ─────────────────────────────────────────────────────────────────

/// Maximum consecutive faults before an extension is quarantined (S1).
///
/// After this many consecutive quarantine-counting faults from `call_tool` or
/// `deliver_event`, the registry marks the extension quarantined and returns
/// [`ExtensionFault::Quarantined`] for all subsequent calls without invoking the
/// instance. Configured timeouts do not increment this counter. A single
/// successful call before reaching the threshold resets it.
pub const MAX_CONSECUTIVE_FAILURES: u32 = 3;

// ── ExtensionId ───────────────────────────────────────────────────────────────

/// A stable identifier for a registered extension, derived from its manifest name.
///
/// `ExtensionId` is the namespace key used in [`ExtensionRegistry::declared_tools`]
/// to associate each tool with the extension that declared it (spec U1 / 28 MCP merge).
///
/// # Examples
///
/// ```rust
/// use core_engine::domain::extension_host::ExtensionId;
///
/// let id = ExtensionId::new("ast");
/// assert_eq!(id.as_str(), "ast");
/// assert_eq!(id.to_string(), "ast");
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ExtensionId(String);

impl ExtensionId {
    /// Create a new `ExtensionId` from the given name.
    ///
    /// The name should match [`ExtensionManifest::name`] for consistency.
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    /// Return the underlying name string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ExtensionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

// ── RegistrationError ─────────────────────────────────────────────────────────

/// Errors that prevent an extension from being registered.
///
/// # Examples
///
/// ```rust
/// use core_engine::domain::extension_host::{ExtensionRegistry, RegistrationError};
///
/// let registry = ExtensionRegistry::new();
/// assert!(registry.declared_tools().is_empty());
/// ```
#[derive(Clone, Debug, PartialEq)]
pub enum RegistrationError {
    /// A extension with this manifest name is already registered.
    DuplicateName(String),
}

impl std::fmt::Display for RegistrationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuplicateName(name) => {
                write!(f, "an extension named '{name}' is already registered")
            }
        }
    }
}

impl std::error::Error for RegistrationError {}

#[derive(Clone, Debug, PartialEq)]
pub struct ExtensionApplicationError {
    pub code: i32,
    pub message: String,
    pub data: Option<Value>,
}

impl std::fmt::Display for ExtensionApplicationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ExtensionApplicationError {}

#[derive(Clone, Debug, PartialEq)]
pub enum ExtensionCallError {
    Application(ExtensionApplicationError),
    Cancelled,
    Fault(ExtensionFault),
}

impl std::fmt::Display for ExtensionCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Application(error) => error.fmt(f),
            Self::Cancelled => f.write_str("extension invocation cancelled"),
            Self::Fault(fault) => fault.fmt(f),
        }
    }
}

impl std::error::Error for ExtensionCallError {}

impl From<ExtensionFault> for ExtensionCallError {
    fn from(fault: ExtensionFault) -> Self {
        Self::Fault(fault)
    }
}

// ── InvokeError ───────────────────────────────────────────────────────────────

/// Errors returned by [`ExtensionRegistry::invoke`].
#[derive(Clone, Debug, PartialEq)]
pub enum InvokeError {
    /// No registered extension owns the named tool.
    ToolNotFound(String),
    Application(ExtensionApplicationError),
    Cancelled,
    /// The owning extension returned a fault.
    Fault(ExtensionFault),
}

impl std::fmt::Display for InvokeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ToolNotFound(name) => write!(f, "no extension owns tool: {name}"),
            Self::Application(error) => error.fmt(f),
            Self::Cancelled => f.write_str("extension invocation cancelled"),
            Self::Fault(fault) => write!(f, "extension fault: {fault}"),
        }
    }
}

impl std::error::Error for InvokeError {}

pub trait CancellationSignal: Send + Sync {
    fn is_cancelled(&self) -> bool;
}

#[derive(Debug, Default)]
pub struct NeverCancelled;

impl CancellationSignal for NeverCancelled {
    fn is_cancelled(&self) -> bool {
        false
    }
}

#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ExtensionBuildId(String);

impl ExtensionBuildId {
    pub fn from_digest(digest: [u8; 32]) -> Self {
        let mut encoded = String::with_capacity(64);
        for byte in digest {
            write!(&mut encoded, "{byte:02x}").expect("writing to a String cannot fail");
        }
        Self(encoded)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ExtensionBuildId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::fmt::Display for ExtensionBuildId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ExtensionProcessGeneration(u64);

impl ExtensionProcessGeneration {
    pub fn new(generation: u64) -> Self {
        Self(generation)
    }

    pub fn get(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for ExtensionProcessGeneration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Clone)]
pub struct ExtensionSlot {
    shared: Arc<SlotShared>,
}

#[derive(Clone)]
pub(crate) struct WeakExtensionSlot {
    shared: Weak<SlotShared>,
}

impl WeakExtensionSlot {
    pub(crate) fn upgrade(&self) -> Option<ExtensionSlot> {
        self.shared.upgrade().map(|shared| ExtensionSlot { shared })
    }
}

pub struct ReloadToken {
    shared: Weak<SlotShared>,
    id: u64,
    expected: ExtensionProcessGeneration,
}

pub struct ExtensionCallLease {
    shared: Arc<SlotShared>,
    instance: Arc<Mutex<Box<dyn ExtensionInstance>>>,
    _generation: ExtensionProcessGeneration,
}

#[derive(Clone)]
pub struct ExtensionGeneration {
    instance: Arc<Mutex<Box<dyn ExtensionInstance>>>,
    contract_source: Option<Arc<(ExtensionManifest, InitResult)>>,
    build_id: ExtensionBuildId,
    generation: ExtensionProcessGeneration,
    activation: Option<Arc<dyn Fn(WeakExtensionSlot) + Send + Sync>>,
}

struct SlotShared {
    state: Mutex<SlotState>,
    changed: Condvar,
}

struct SlotState {
    current: ExtensionGeneration,
    reload: Option<ReloadState>,
    next_reload_id: u64,
    active_calls: usize,
    stopping: bool,
    quarantined: bool,
}

struct ReloadState {
    id: u64,
    expected: ExtensionProcessGeneration,
    paused: bool,
}

impl ExtensionGeneration {
    pub fn new(
        instance: Box<dyn ExtensionInstance>,
        build_id: ExtensionBuildId,
        generation: ExtensionProcessGeneration,
    ) -> Self {
        let contract_source = instance.initialized_contract_source().map(Arc::new);
        Self {
            instance: Arc::new(Mutex::new(instance)),
            contract_source,
            build_id,
            generation,
            activation: None,
        }
    }

    pub(crate) fn with_activation(
        mut self,
        activation: Arc<dyn Fn(WeakExtensionSlot) + Send + Sync>,
    ) -> Self {
        self.activation = Some(activation);
        self
    }

    fn activate(&self, slot: WeakExtensionSlot) {
        if let Some(activation) = &self.activation {
            activation(slot);
        }
    }

    pub fn routing_instance(&self) -> Arc<Mutex<Box<dyn ExtensionInstance>>> {
        Arc::clone(&self.instance)
    }

    pub fn contract_source(&self) -> Option<(ExtensionManifest, InitResult)> {
        self.contract_source
            .as_ref()
            .map(|source| source.as_ref().clone())
            .or_else(|| {
                self.instance
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .initialized_contract_source()
            })
    }

    pub(crate) fn replace_routing_instance(mut self, instance: Box<dyn ExtensionInstance>) -> Self {
        self.instance = Arc::new(Mutex::new(instance));
        self
    }

    pub(crate) fn with_process_generation(&self, generation: ExtensionProcessGeneration) -> Self {
        Self {
            instance: Arc::clone(&self.instance),
            contract_source: self.contract_source.clone(),
            build_id: self.build_id.clone(),
            generation,
            activation: self.activation.clone(),
        }
    }

    pub fn build_id(&self) -> &ExtensionBuildId {
        &self.build_id
    }

    pub fn generation(&self) -> ExtensionProcessGeneration {
        self.generation
    }

    pub fn shutdown_until(self, deadline: Instant) -> Result<(), ExtensionFault> {
        self.instance
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .shutdown_until(deadline)
    }
}

pub struct CommitGenerationError {
    error: ExtensionSlotError,
    candidate: ExtensionGeneration,
}

impl CommitGenerationError {
    pub fn into_parts(self) -> (ExtensionSlotError, ExtensionGeneration) {
        (self.error, self.candidate)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtensionSlotError {
    ReloadInProgress,
    Quarantined,
    Stopping,
    Cancelled,
    DrainDeadlineExceeded,
    GenerationChanged,
}

impl ExtensionSlot {
    fn new(generation: ExtensionGeneration) -> Self {
        let slot = Self {
            shared: Arc::new(SlotShared {
                state: Mutex::new(SlotState {
                    current: generation,
                    reload: None,
                    next_reload_id: 1,
                    active_calls: 0,
                    stopping: false,
                    quarantined: false,
                }),
                changed: Condvar::new(),
            }),
        };
        slot.current_generation().activate(slot.downgrade());
        slot
    }

    pub(crate) fn downgrade(&self) -> WeakExtensionSlot {
        WeakExtensionSlot {
            shared: Arc::downgrade(&self.shared),
        }
    }

    pub fn try_begin_reload(
        &self,
        expected: ExtensionProcessGeneration,
    ) -> Result<ReloadToken, ExtensionSlotError> {
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.stopping {
            return Err(ExtensionSlotError::Stopping);
        }
        if state.quarantined {
            return Err(ExtensionSlotError::Quarantined);
        }
        if state.reload.is_some() {
            return Err(ExtensionSlotError::ReloadInProgress);
        }
        if state.current.generation() != expected {
            return Err(ExtensionSlotError::GenerationChanged);
        }
        let id = state.next_reload_id;
        state.next_reload_id = state.next_reload_id.wrapping_add(1);
        state.reload = Some(ReloadState {
            id,
            expected,
            paused: false,
        });
        Ok(ReloadToken {
            shared: Arc::downgrade(&self.shared),
            id,
            expected,
        })
    }

    pub fn acquire_call(
        &self,
        cancellation: &dyn CancellationSignal,
    ) -> Result<ExtensionCallLease, ExtensionSlotError> {
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if state.stopping {
                return Err(ExtensionSlotError::Stopping);
            }
            if state.quarantined {
                return Err(ExtensionSlotError::Quarantined);
            }
            if cancellation.is_cancelled() {
                return Err(ExtensionSlotError::Cancelled);
            }
            if !state.reload.as_ref().is_some_and(|reload| reload.paused) {
                let instance = state.current.routing_instance();
                let generation = state.current.generation();
                state.active_calls += 1;
                return Ok(ExtensionCallLease {
                    shared: Arc::clone(&self.shared),
                    instance,
                    _generation: generation,
                });
            }
            let (next, _) = self
                .shared
                .changed
                .wait_timeout(state, Duration::from_millis(10))
                .unwrap_or_else(|poison| poison.into_inner());
            state = next;
        }
    }

    pub(crate) fn current_generation(&self) -> ExtensionGeneration {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .current
            .clone()
    }

    pub fn pause_admission(&self, token: &ReloadToken) -> Result<(), ExtensionSlotError> {
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        Self::validate_token(&self.shared, &state, token)?;
        if state.stopping {
            return Err(ExtensionSlotError::Stopping);
        }
        state
            .reload
            .as_mut()
            .expect("validated reload token")
            .paused = true;
        Ok(())
    }

    pub fn wait_for_drain(
        &self,
        token: &ReloadToken,
        deadline: Instant,
        cancellation: &dyn CancellationSignal,
    ) -> Result<(), ExtensionSlotError> {
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            Self::validate_token(&self.shared, &state, token)?;
            if state.stopping {
                return Err(ExtensionSlotError::GenerationChanged);
            }
            if cancellation.is_cancelled() {
                return Err(ExtensionSlotError::Cancelled);
            }
            if state.active_calls == 0 {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(ExtensionSlotError::DrainDeadlineExceeded);
            }
            let wait = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(10));
            let (next, _) = self
                .shared
                .changed
                .wait_timeout(state, wait)
                .unwrap_or_else(|poison| poison.into_inner());
            state = next;
        }
    }

    pub fn commit_generation(
        &self,
        token: ReloadToken,
        candidate: ExtensionGeneration,
    ) -> Result<ExtensionGeneration, CommitGenerationError> {
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        let valid = Self::validate_token(&self.shared, &state, &token).is_ok()
            && !state.stopping
            && state.current.generation() == token.expected
            && state.active_calls == 0
            && state.reload.as_ref().is_some_and(|reload| reload.paused);
        if !valid {
            let belongs_to_slot = token
                .shared
                .upgrade()
                .is_some_and(|shared| Arc::ptr_eq(&shared, &self.shared));
            if belongs_to_slot
                && state
                    .reload
                    .as_ref()
                    .is_some_and(|reload| reload.id == token.id)
            {
                state.reload = None;
                self.shared.changed.notify_all();
            }
            return Err(CommitGenerationError {
                error: ExtensionSlotError::GenerationChanged,
                candidate,
            });
        }
        let previous = std::mem::replace(&mut state.current, candidate);
        // Publish the candidate first, then bind supervision and enable
        // mutation while admission is still locked. A candidate reader can
        // therefore never observe Active while the prior generation is current.
        state.current.activate(self.downgrade());
        state.reload = None;
        self.shared.changed.notify_all();
        Ok(previous)
    }

    pub fn abort_reload(&self, token: ReloadToken) {
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        if token
            .shared
            .upgrade()
            .is_some_and(|shared| Arc::ptr_eq(&shared, &self.shared))
            && state
                .reload
                .as_ref()
                .is_some_and(|reload| reload.id == token.id)
        {
            state.reload = None;
            self.shared.changed.notify_all();
        }
    }

    /// Atomically publish a supervisor-owned replacement after the current
    /// process generation fails. Any in-progress reload was validated against
    /// the failed generation and is invalidated before queued admission wakes.
    pub(crate) fn supervise_generation(
        &self,
        expected: ExtensionProcessGeneration,
        replacement: ExtensionGeneration,
    ) -> Result<ExtensionGeneration, CommitGenerationError> {
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.stopping {
            return Err(CommitGenerationError {
                error: ExtensionSlotError::Stopping,
                candidate: replacement,
            });
        }
        if state.current.generation() != expected {
            return Err(CommitGenerationError {
                error: ExtensionSlotError::GenerationChanged,
                candidate: replacement,
            });
        }
        let previous = std::mem::replace(&mut state.current, replacement);
        state.reload = None;
        self.shared.changed.notify_all();
        Ok(previous)
    }

    pub fn stop(&self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        state.stopping = true;
        state.reload = None;
        self.shared.changed.notify_all();
    }

    fn validate_token(
        shared: &Arc<SlotShared>,
        state: &SlotState,
        token: &ReloadToken,
    ) -> Result<(), ExtensionSlotError> {
        let belongs_to_slot = token
            .shared
            .upgrade()
            .is_some_and(|owner| Arc::ptr_eq(&owner, shared));
        let matches_reload = state
            .reload
            .as_ref()
            .is_some_and(|reload| reload.id == token.id && reload.expected == token.expected);
        if belongs_to_slot && matches_reload && state.current.generation() == token.expected {
            Ok(())
        } else {
            Err(ExtensionSlotError::GenerationChanged)
        }
    }

    fn quarantine(&self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        state.quarantined = true;
        self.shared.changed.notify_all();
    }
}

impl ExtensionCallLease {
    pub(crate) fn routing_instance(&self) -> Arc<Mutex<Box<dyn ExtensionInstance>>> {
        Arc::clone(&self.instance)
    }

    #[cfg(test)]
    pub(crate) fn generation(&self) -> ExtensionProcessGeneration {
        self._generation
    }
}

impl Drop for ExtensionCallLease {
    fn drop(&mut self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        state.active_calls = state.active_calls.saturating_sub(1);
        self.shared.changed.notify_all();
    }
}

pub struct EventFence {
    state: EventFenceState,
}

enum EventFenceState {
    Idle,
    Armed {
        generation: ExtensionProcessGeneration,
        cut: u64,
        capacity: NonZeroUsize,
        buffered: Vec<(u64, extension_protocol::Event)>,
    },
    Cancelled {
        generation: ExtensionProcessGeneration,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventFenceError {
    AlreadyArmed,
    CapacityExceeded,
    GenerationMismatch,
    Cancelled,
}

impl EventFence {
    pub fn new() -> Self {
        Self {
            state: EventFenceState::Idle,
        }
    }

    pub fn arm(
        &mut self,
        candidate_generation: ExtensionProcessGeneration,
        cut: u64,
        capacity: NonZeroUsize,
    ) -> Result<(), EventFenceError> {
        if !matches!(self.state, EventFenceState::Idle) {
            return Err(EventFenceError::AlreadyArmed);
        }
        self.state = EventFenceState::Armed {
            generation: candidate_generation,
            cut,
            capacity,
            buffered: Vec::with_capacity(capacity.get()),
        };
        Ok(())
    }

    pub fn accept(
        &mut self,
        candidate_generation: ExtensionProcessGeneration,
        sequence: u64,
        event: extension_protocol::Event,
    ) -> Result<(), EventFenceError> {
        match &mut self.state {
            EventFenceState::Idle => Err(EventFenceError::GenerationMismatch),
            EventFenceState::Cancelled { generation } => {
                if *generation == candidate_generation {
                    Err(EventFenceError::Cancelled)
                } else {
                    Err(EventFenceError::GenerationMismatch)
                }
            }
            EventFenceState::Armed {
                generation,
                cut,
                capacity,
                buffered,
            } => {
                if *generation != candidate_generation {
                    return Err(EventFenceError::GenerationMismatch);
                }
                if sequence <= *cut {
                    return Ok(());
                }
                if buffered.len() == capacity.get() {
                    return Err(EventFenceError::CapacityExceeded);
                }
                buffered.push((sequence, event));
                Ok(())
            }
        }
    }

    pub fn take_buffered(
        &mut self,
        candidate_generation: ExtensionProcessGeneration,
    ) -> Result<Vec<(u64, extension_protocol::Event)>, EventFenceError> {
        match &mut self.state {
            EventFenceState::Idle => Err(EventFenceError::GenerationMismatch),
            EventFenceState::Cancelled { generation } => {
                if *generation == candidate_generation {
                    Err(EventFenceError::Cancelled)
                } else {
                    Err(EventFenceError::GenerationMismatch)
                }
            }
            EventFenceState::Armed {
                generation,
                buffered,
                ..
            } => {
                if *generation != candidate_generation {
                    return Err(EventFenceError::GenerationMismatch);
                }
                Ok(std::mem::take(buffered))
            }
        }
    }

    pub fn cancel(
        &mut self,
        candidate_generation: ExtensionProcessGeneration,
    ) -> Result<(), EventFenceError> {
        let generation = match &self.state {
            EventFenceState::Idle => return Err(EventFenceError::GenerationMismatch),
            EventFenceState::Cancelled { generation } => {
                return if *generation == candidate_generation {
                    Err(EventFenceError::Cancelled)
                } else {
                    Err(EventFenceError::GenerationMismatch)
                };
            }
            EventFenceState::Armed { generation, .. } => *generation,
        };
        if generation != candidate_generation {
            return Err(EventFenceError::GenerationMismatch);
        }
        self.state = EventFenceState::Cancelled { generation };
        Ok(())
    }
}

impl Default for EventFence {
    fn default() -> Self {
        Self::new()
    }
}

// ── ExtensionInstance ─────────────────────────────────────────────────────────

/// The host-side abstraction over a single running extension (spec 22 U3).
///
/// The sidecar adapter (spec 23) implements this trait to wrap a live child
/// process communicating via JSON-RPC 2.0 over stdio. Tests use fake
/// implementations with no process machinery (DoD).
///
/// # Object safety
///
/// The trait is intentionally object-safe so each instance can be boxed and
/// dispatched through dynamic dispatch.
///
/// # Mutability contract
///
/// `call_tool`, `deliver_event`, and `shutdown` take `&mut self` because
/// subprocess I/O requires exclusive access. The registry wraps each instance in
/// a `Mutex` to satisfy `&self` callers while still providing exclusive access.
pub trait ExtensionInstance: Send {
    /// Return the manifest this extension declared at initialization time.
    ///
    /// The manifest is immutable for the extension's lifetime: tools and event
    /// subscriptions do not change after registration.
    fn manifest(&self) -> &ExtensionManifest;

    fn initialized_contract_source(&self) -> Option<(ExtensionManifest, InitResult)> {
        None
    }

    fn discovered_build_id(&self) -> Option<&ExtensionBuildId> {
        None
    }

    /// Invoke a named tool with the provided parameters.
    ///
    /// # Errors
    ///
    /// Returns an [`ExtensionCallError`] when the extension reports an
    /// application error or encounters a runtime/protocol fault.
    fn call_tool(
        &mut self,
        name: &str,
        params: Value,
        cancellation: &dyn CancellationSignal,
    ) -> Result<Value, ExtensionCallError>;

    /// Deliver a workspace event to this extension instance.
    ///
    /// The registry only calls this for events the extension subscribed to in
    /// its manifest (EV2). Unsubscribed events are never delivered.
    ///
    /// # Errors
    ///
    /// Returns an [`ExtensionFault`] on any runtime or protocol error.
    fn deliver_event(&mut self, event: extension_protocol::Event) -> Result<(), ExtensionFault>;

    /// Gracefully shut down this extension instance.
    ///
    /// Called by the registry on drop or explicit shutdown. Implementations
    /// should send the `shutdown` request and wait for the process to exit.
    fn shutdown(&mut self);

    fn shutdown_until(&mut self, _deadline: Instant) -> Result<(), ExtensionFault> {
        self.shutdown();
        Ok(())
    }
}

// ── Private handle ────────────────────────────────────────────────────────────

/// Per-extension slot: cached manifest + locked instance + quarantine state.
#[derive(Clone)]
struct ExtensionHandle {
    /// Cached (immutable for the extension's lifetime) manifest.
    manifest: ExtensionManifest,
    route: ExtensionRoute,
    /// Consecutive-fault counter for quarantine policy (S1).
    ///
    /// Kept outside the instance mutex so quarantine-only reads don't block on
    /// an in-flight sidecar RPC. Any path that invokes the instance acquires
    /// the instance lock first, then checks and updates this counter before
    /// releasing that lock. This makes each invocation and its quarantine
    /// transition one serialized state change.
    ///
    /// Decision: `Mutex<u32>` separate from `Mutex<Box<dyn ExtensionInstance>>`.
    /// Why: the instance lock can be held for the full duration of an RPC call
    ///      (ms–s), while quarantine-only reads should remain cheap.
    consecutive_faults: Arc<Mutex<u32>>,
}

#[derive(Clone)]
enum ExtensionRoute {
    Legacy(Arc<Mutex<Box<dyn ExtensionInstance>>>),
    Reloadable(Arc<ExtensionSlot>),
}

impl ExtensionHandle {
    fn new(instance: Box<dyn ExtensionInstance>) -> Self {
        let manifest = instance.manifest().clone();
        Self {
            manifest,
            route: ExtensionRoute::Legacy(Arc::new(Mutex::new(instance))),
            consecutive_faults: Arc::new(Mutex::new(0)),
        }
    }

    fn new_generation(generation: ExtensionGeneration) -> Self {
        let manifest = generation
            .routing_instance()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .manifest()
            .clone();
        Self {
            manifest,
            route: ExtensionRoute::Reloadable(Arc::new(ExtensionSlot::new(generation))),
            consecutive_faults: Arc::new(Mutex::new(0)),
        }
    }

    fn acquire_instance(
        &self,
        cancellation: &dyn CancellationSignal,
    ) -> Result<AcquiredInstance, ExtensionSlotError> {
        match &self.route {
            ExtensionRoute::Legacy(instance) => Ok(AcquiredInstance {
                instance: Arc::clone(instance),
                _lease: None,
            }),
            ExtensionRoute::Reloadable(slot) => {
                let lease = slot.acquire_call(cancellation)?;
                Ok(AcquiredInstance {
                    instance: lease.routing_instance(),
                    _lease: Some(lease),
                })
            }
        }
    }

    fn slot(&self) -> Option<Arc<ExtensionSlot>> {
        match &self.route {
            ExtensionRoute::Legacy(_) => None,
            ExtensionRoute::Reloadable(slot) => Some(Arc::clone(slot)),
        }
    }

    /// Check whether this extension is currently quarantined.
    fn is_quarantined(&self) -> bool {
        *self
            .consecutive_faults
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            >= MAX_CONSECUTIVE_FAILURES
    }

    /// Record a successful call: reset the consecutive-fault counter.
    fn record_success(&self) {
        *self
            .consecutive_faults
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = 0;
    }

    /// Record a fault: increment the counter. Returns the new counter value.
    fn record_fault(&self) -> u32 {
        let mut guard = self
            .consecutive_faults
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        *guard += 1;
        if *guard >= MAX_CONSECUTIVE_FAILURES
            && let ExtensionRoute::Reloadable(slot) = &self.route
        {
            slot.quarantine();
        }
        *guard
    }
}

struct AcquiredInstance {
    instance: Arc<Mutex<Box<dyn ExtensionInstance>>>,
    _lease: Option<ExtensionCallLease>,
}

fn counts_toward_quarantine(fault: &ExtensionFault) -> bool {
    !matches!(fault, ExtensionFault::Timeout { .. })
}

// ── ExtensionRegistry ─────────────────────────────────────────────────────────

/// Registry implementing [`ExtensionHostPort`]: stores extension instances,
/// fans out workspace events, routes tool calls, and enforces quarantine policy.
///
/// # Registration
///
/// Call [`register`][Self::register] once per extension at startup. The registry
/// takes ownership of the boxed instance. Tools and event subscriptions are
/// read from the manifest on every relevant operation.
///
/// # Subscription filtering (EV2)
///
/// On `on_file_indexed` / `on_file_changed`, only instances whose manifest
/// subscribes to the corresponding event kind receive delivery. Unsubscribed
/// instances incur zero overhead.
///
/// # Error isolation (UN1)
///
/// If `deliver_event` returns a fault for one instance, the registry records it,
/// increments that extension's fault counter, and continues delivering to the
/// remaining instances. One bad extension cannot block others.
///
/// # Quarantine (S1 / AC5)
///
/// After [`MAX_CONSECUTIVE_FAILURES`] consecutive faults (from `call_tool` or
/// `deliver_event`), the extension is quarantined: all subsequent tool calls and
/// event deliveries return [`ExtensionFault::Quarantined`] without contacting
/// the instance. A successful call before the limit resets the counter.
///
/// # No-op when empty (OP1)
///
/// An empty registry is a no-op: events fire but nothing happens;
/// `declared_tools` returns an empty `Vec`.
///
/// # Examples
///
/// ```rust
/// use core_engine::domain::extension_host::ExtensionRegistry;
///
/// let registry = ExtensionRegistry::new();
/// // No extensions registered — declared_tools is empty (OP1 / AC6).
/// assert!(registry.declared_tools().is_empty());
/// ```
pub struct ExtensionRegistry {
    handles: Vec<ExtensionHandle>,
    slots: HashMap<ExtensionId, Arc<ExtensionSlot>>,
    deferred_events: Arc<Mutex<Vec<DeferredEvent>>>,
}

pub(crate) struct PreparedExtensionCall {
    handle: ExtensionHandle,
    handles: Vec<ExtensionHandle>,
    deferred_events: Arc<Mutex<Vec<DeferredEvent>>>,
}

pub(crate) struct PreparedExtensionEvent {
    handles: Vec<ExtensionHandle>,
    deferred_events: Arc<Mutex<Vec<DeferredEvent>>>,
    event_method: &'static str,
    event: extension_protocol::Event,
}

struct DeferredEvent {
    extension_name: String,
    event: extension_protocol::Event,
}

impl std::fmt::Debug for ExtensionRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtensionRegistry")
            .field("extension_count", &self.handles.len())
            .finish()
    }
}

impl ExtensionRegistry {
    /// Create an empty registry (no extensions registered).
    ///
    /// Lifecycle events are no-ops until at least one extension is registered (OP1).
    #[must_use]
    pub fn new() -> Self {
        Self {
            handles: Vec::new(),
            slots: HashMap::new(),
            deferred_events: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Register an extension instance with the registry (EV1).
    ///
    /// The registry takes ownership of the boxed instance. The manifest is
    /// cached on registration for cheap reads.
    ///
    /// # Errors
    ///
    /// Returns [`RegistrationError::DuplicateName`] when an extension with the
    /// same manifest name is already registered.
    ///
    /// # Examples
    ///
    /// See [`ExtensionRegistry`] doc examples for usage.
    pub fn register(
        &mut self,
        instance: Box<dyn ExtensionInstance>,
    ) -> Result<(), RegistrationError> {
        let new_name = instance.manifest().name.clone();

        if self.handles.iter().any(|h| h.manifest.name == new_name) {
            return Err(RegistrationError::DuplicateName(new_name));
        }

        self.handles.push(ExtensionHandle::new(instance));
        Ok(())
    }

    pub fn register_generation(
        &mut self,
        generation: ExtensionGeneration,
    ) -> Result<(), RegistrationError> {
        let new_name = generation
            .routing_instance()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .manifest()
            .name
            .clone();
        if self
            .handles
            .iter()
            .any(|handle| handle.manifest.name == new_name)
        {
            return Err(RegistrationError::DuplicateName(new_name));
        }
        let handle = ExtensionHandle::new_generation(generation);
        let extension_id = ExtensionId::new(new_name);
        self.slots.insert(
            extension_id,
            handle.slot().expect("generation-backed handle has a slot"),
        );
        self.handles.push(handle);
        Ok(())
    }

    pub fn resolve_slot_for_tool(
        &self,
        namespaced_tool: &str,
    ) -> Option<(ExtensionId, Arc<ExtensionSlot>, String)> {
        self.handles.iter().find_map(|handle| {
            let extension_id = ExtensionId::new(handle.manifest.name.clone());
            let slot = Arc::clone(self.slots.get(&extension_id)?);
            handle.manifest.tools.iter().find_map(|tool| {
                let public_name = format!("tower_{}_{}", handle.manifest.name, tool.name);
                (public_name == namespaced_tool)
                    .then(|| (extension_id.clone(), Arc::clone(&slot), tool.name.clone()))
            })
        })
    }

    /// Return all tools declared by registered extensions, each tagged by
    /// extension identity (U1).
    ///
    /// Each tool name is NOT yet prefixed here — the MCP merge layer (spec 28)
    /// applies the `tower_<ext>_<tool>` namespace at merge time. The [`ExtensionId`]
    /// provides the extension name for that prefix.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use core_engine::domain::extension_host::ExtensionRegistry;
    ///
    /// let registry = ExtensionRegistry::new();
    /// assert!(registry.declared_tools().is_empty());
    /// ```
    pub fn declared_tools(&self) -> Vec<(ExtensionId, ToolDecl)> {
        self.handles
            .iter()
            .flat_map(|h| {
                let id = ExtensionId::new(h.manifest.name.clone());
                h.manifest
                    .tools
                    .iter()
                    .map(move |tool| (id.clone(), tool.clone()))
            })
            .collect()
    }

    /// Return the identities of every registered extension, including providers
    /// whose manifest declares no tools.
    pub(crate) fn registered_extension_ids(&self) -> Vec<ExtensionId> {
        self.handles
            .iter()
            .map(|handle| ExtensionId::new(handle.manifest.name.clone()))
            .collect()
    }

    /// Invoke a named tool, routing to the owning extension instance (U2 / AC3).
    ///
    /// The `tool_name` is the bare tool name as declared in the extension's
    /// manifest (without the `tower_<ext>_` prefix). The caller (MCP merge layer,
    /// spec 28) strips the prefix before calling here.
    ///
    /// # Routing
    ///
    /// The first registered extension whose manifest declares a tool with this
    /// name is selected as the owner. If no extension owns the tool,
    /// [`InvokeError::ToolNotFound`] is returned.
    ///
    /// # Quarantine
    ///
    /// If the owning extension is quarantined, [`InvokeError::Fault`] wrapping
    /// [`ExtensionFault::Quarantined`] is returned immediately without invoking
    /// the instance.
    ///
    /// # Errors
    ///
    /// - [`InvokeError::ToolNotFound`] — no extension owns `tool_name`.
    /// - [`InvokeError::Application`] — the extension rejected the tool call.
    /// - [`InvokeError::Fault`] — the owning extension returned a fault (or is
    ///   quarantined).
    pub fn invoke(
        &self,
        tool_name: &str,
        params: Value,
        cancellation: &dyn CancellationSignal,
    ) -> Result<Value, InvokeError> {
        self.prepare_invoke(tool_name)?
            .invoke(tool_name, params, cancellation)
    }

    pub(crate) fn prepare_invoke(
        &self,
        tool_name: &str,
    ) -> Result<PreparedExtensionCall, InvokeError> {
        let handle = self
            .handles
            .iter()
            .find(|h| h.manifest.tools.iter().any(|t| t.name == tool_name))
            .ok_or_else(|| InvokeError::ToolNotFound(tool_name.to_owned()))?;
        Ok(self.prepare_handle(handle))
    }

    /// Invoke a tool declared by a specific extension.
    ///
    /// The MCP merge layer has already matched the fully namespaced public tool
    /// name, so it must preserve that extension identity when local tool names
    /// collide across extensions.
    pub fn invoke_extension(
        &self,
        extension_id: &ExtensionId,
        tool_name: &str,
        params: Value,
        cancellation: &dyn CancellationSignal,
    ) -> Result<Value, InvokeError> {
        self.prepare_invoke_extension(extension_id, tool_name)?
            .invoke(tool_name, params, cancellation)
    }

    pub(crate) fn prepare_invoke_extension(
        &self,
        extension_id: &ExtensionId,
        tool_name: &str,
    ) -> Result<PreparedExtensionCall, InvokeError> {
        let handle = self
            .handles
            .iter()
            .find(|h| {
                h.manifest.name == extension_id.as_str()
                    && h.manifest.tools.iter().any(|t| t.name == tool_name)
            })
            .ok_or_else(|| InvokeError::ToolNotFound(tool_name.to_owned()))?;
        Ok(self.prepare_handle(handle))
    }

    fn prepare_handle(&self, handle: &ExtensionHandle) -> PreparedExtensionCall {
        PreparedExtensionCall {
            handle: handle.clone(),
            handles: self.handles.clone(),
            deferred_events: Arc::clone(&self.deferred_events),
        }
    }

    pub(crate) fn prepare_file_indexed(
        &self,
        id: FileId,
        path: &crate::domain::RelativePath,
    ) -> PreparedExtensionEvent {
        self.prepare_event(
            "event/fileIndexed",
            extension_protocol::Event::FileIndexed {
                file_id: id.index() as u64,
                path: path.as_str().to_owned(),
            },
        )
    }

    pub(crate) fn prepare_file_changed(
        &self,
        id: FileId,
        path: &crate::domain::RelativePath,
    ) -> PreparedExtensionEvent {
        self.prepare_event(
            "event/fileChanged",
            extension_protocol::Event::FileChanged {
                file_id: id.index() as u64,
                path: path.as_str().to_owned(),
            },
        )
    }

    pub(crate) fn prepare_file_deleted(
        &self,
        path: &crate::domain::RelativePath,
    ) -> PreparedExtensionEvent {
        self.prepare_event(
            "event/fileDeleted",
            extension_protocol::Event::FileDeleted {
                path: path.as_str().to_owned(),
            },
        )
    }

    fn prepare_event(
        &self,
        event_method: &'static str,
        event: extension_protocol::Event,
    ) -> PreparedExtensionEvent {
        PreparedExtensionEvent {
            handles: self.handles.clone(),
            deferred_events: Arc::clone(&self.deferred_events),
            event_method,
            event,
        }
    }

    fn invoke_handle(
        handle: &ExtensionHandle,
        tool_name: &str,
        params: Value,
        cancellation: &dyn CancellationSignal,
    ) -> Result<Value, InvokeError> {
        if handle.is_quarantined() {
            return Err(InvokeError::Fault(ExtensionFault::Quarantined));
        }

        let acquired = handle
            .acquire_instance(cancellation)
            .map_err(slot_error_to_invoke_error)?;
        let mut instance = acquired.instance.lock().unwrap_or_else(|p| p.into_inner());
        if handle.is_quarantined() {
            return Err(InvokeError::Fault(ExtensionFault::Quarantined));
        }

        let result = instance.call_tool(tool_name, params, cancellation);

        match result {
            Ok(value) => {
                handle.record_success();
                Ok(value)
            }
            Err(ExtensionCallError::Application(error)) => Err(InvokeError::Application(error)),
            Err(ExtensionCallError::Cancelled) => Err(InvokeError::Cancelled),
            Err(ExtensionCallError::Fault(fault)) => {
                if counts_toward_quarantine(&fault) {
                    handle.record_fault();
                }
                Err(InvokeError::Fault(fault))
            }
        }
    }

    // ── Private fan-out helper ─────────────────────────────────────────────

    /// Fan out an event to all instances subscribed to `event_method`.
    ///
    /// `event_method` is the string subscription key from the manifest (e.g.
    /// `"event/fileIndexed"`). Only instances whose manifest `events.subscribe`
    /// contains this key receive the delivery.
    ///
    /// Faults from individual instances are isolated (UN1): the counter is
    /// incremented, a warning is printed to stderr, and delivery continues to
    /// remaining instances.
    fn fan_out(
        handles: &[ExtensionHandle],
        deferred_events: &Mutex<Vec<DeferredEvent>>,
        event_method: &str,
        make_event: impl Fn() -> extension_protocol::Event,
    ) {
        for handle in handles {
            if !handle
                .manifest
                .events
                .subscribe
                .contains(&event_method.to_owned())
            {
                continue;
            }

            if handle.is_quarantined() {
                // Quarantined extensions receive no deliveries (S1).
                continue;
            }

            let event = make_event();
            let acquired = match handle.acquire_instance(&NeverCancelled) {
                Ok(acquired) => acquired,
                Err(_) => continue,
            };
            let mut instance = match acquired.instance.try_lock() {
                Ok(instance) => instance,
                Err(TryLockError::Poisoned(poison)) => poison.into_inner(),
                Err(TryLockError::WouldBlock) => {
                    deferred_events
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(DeferredEvent {
                            extension_name: handle.manifest.name.clone(),
                            event,
                        });
                    continue;
                }
            };
            if handle.is_quarantined() {
                continue;
            }
            let result = instance.deliver_event(event);

            match result {
                Ok(()) => {
                    handle.record_success();
                }
                Err(fault) => {
                    if counts_toward_quarantine(&fault) {
                        let count = handle.record_fault();
                        eprintln!(
                            "[tower] extension '{}' deliver_event fault ({count}/{MAX_CONSECUTIVE_FAILURES}): {}",
                            handle.manifest.name,
                            event_fault_label(&fault)
                        );
                    }
                }
            }
        }
    }

    fn drain_deferred_events(
        handles: &[ExtensionHandle],
        deferred_events: &Mutex<Vec<DeferredEvent>>,
    ) {
        loop {
            let events = {
                let mut guard = deferred_events.lock().unwrap_or_else(|p| p.into_inner());
                if guard.is_empty() {
                    return;
                }
                std::mem::take(&mut *guard)
            };

            let mut still_busy = Vec::new();
            for deferred in events {
                let Some(handle) = handles
                    .iter()
                    .find(|handle| handle.manifest.name == deferred.extension_name)
                else {
                    continue;
                };
                if handle.is_quarantined() {
                    continue;
                }
                let acquired = match handle.acquire_instance(&NeverCancelled) {
                    Ok(acquired) => acquired,
                    Err(_) => continue,
                };
                let mut instance = match acquired.instance.try_lock() {
                    Ok(instance) => instance,
                    Err(TryLockError::Poisoned(poison)) => poison.into_inner(),
                    Err(TryLockError::WouldBlock) => {
                        still_busy.push(deferred);
                        continue;
                    }
                };
                if handle.is_quarantined() {
                    continue;
                }
                let result = instance.deliver_event(deferred.event);
                match result {
                    Ok(()) => handle.record_success(),
                    Err(fault) => {
                        if counts_toward_quarantine(&fault) {
                            let count = handle.record_fault();
                            eprintln!(
                                "[tower] extension '{}' deferred deliver_event fault ({count}/{MAX_CONSECUTIVE_FAILURES}): {}",
                                handle.manifest.name,
                                event_fault_label(&fault)
                            );
                        }
                    }
                }
            }

            if !still_busy.is_empty() {
                deferred_events
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .extend(still_busy);
                return;
            }
        }
    }
}

impl PreparedExtensionCall {
    pub(crate) fn invoke(
        self,
        tool_name: &str,
        params: Value,
        cancellation: &dyn CancellationSignal,
    ) -> Result<Value, InvokeError> {
        let result =
            ExtensionRegistry::invoke_handle(&self.handle, tool_name, params, cancellation);
        ExtensionRegistry::drain_deferred_events(&self.handles, &self.deferred_events);
        result
    }
}

impl PreparedExtensionEvent {
    pub(crate) fn deliver(self) {
        ExtensionRegistry::fan_out(
            &self.handles,
            &self.deferred_events,
            self.event_method,
            || self.event.clone(),
        );
    }
}

fn slot_error_to_invoke_error(error: ExtensionSlotError) -> InvokeError {
    match error {
        ExtensionSlotError::Cancelled => InvokeError::Cancelled,
        ExtensionSlotError::Quarantined => InvokeError::Fault(ExtensionFault::Quarantined),
        ExtensionSlotError::Stopping
        | ExtensionSlotError::ReloadInProgress
        | ExtensionSlotError::DrainDeadlineExceeded
        | ExtensionSlotError::GenerationChanged => {
            InvokeError::Fault(ExtensionFault::Crashed { code: None })
        }
    }
}

// Never print sidecar-controlled error payloads to the daemon's public stderr.
fn event_fault_label(fault: &ExtensionFault) -> &'static str {
    match fault {
        ExtensionFault::Timeout { .. } => "extension timed out",
        ExtensionFault::Crashed { .. } => "extension crashed",
        ExtensionFault::ProtocolError { .. } => "extension protocol error",
        ExtensionFault::Quarantined => "extension is quarantined",
    }
}

impl Default for ExtensionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ExtensionRegistry {
    /// Shut down every extension instance cleanly before dropping.
    fn drop(&mut self) {
        for handle in &mut self.handles {
            if let ExtensionRoute::Reloadable(slot) = &handle.route {
                slot.stop();
            }
            let instance = match &handle.route {
                ExtensionRoute::Legacy(instance) => Arc::clone(instance),
                ExtensionRoute::Reloadable(slot) => {
                    let state = slot.shared.state.lock().unwrap_or_else(|p| p.into_inner());
                    state.current.routing_instance()
                }
            };
            if let Ok(mut inst) = instance.lock() {
                inst.shutdown();
            }
        }
    }
}

impl ExtensionHostPort for ExtensionRegistry {
    /// Called after a file has been indexed (EV2).
    ///
    /// Fans out `event/fileIndexed` to all subscribed instances.
    fn on_file_indexed(&self, id: FileId, path: &crate::domain::RelativePath) {
        self.prepare_file_indexed(id, path).deliver();
    }

    /// Called after a file's content has changed (EV2).
    ///
    /// Fans out `event/fileChanged` to all subscribed instances.
    fn on_file_changed(&self, id: FileId, path: &crate::domain::RelativePath) {
        self.prepare_file_changed(id, path).deliver();
    }

    /// Called after a file has been deleted (spec 27 EV1).
    ///
    /// Fans out `event/fileDeleted` to all subscribed instances.
    fn on_file_deleted(&self, path: &crate::domain::RelativePath) {
        self.prepare_file_deleted(path).deliver();
    }

    fn declared_tools(&self) -> Vec<(ExtensionId, ToolDecl)> {
        Self::declared_tools(self)
    }

    fn invoke(
        &self,
        tool_name: &str,
        params: Value,
        cancellation: &dyn CancellationSignal,
    ) -> Result<Value, InvokeError> {
        Self::invoke(self, tool_name, params, cancellation)
    }

    fn invoke_extension(
        &self,
        extension_id: &ExtensionId,
        tool_name: &str,
        params: Value,
        cancellation: &dyn CancellationSignal,
    ) -> Result<Value, InvokeError> {
        Self::invoke_extension(self, extension_id, tool_name, params, cancellation)
    }

    fn extension_slot(&self, extension_id: &ExtensionId) -> Option<Arc<ExtensionSlot>> {
        self.slots.get(extension_id).cloned()
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use extension_protocol::{
        Capability, Event, ExtensionFault, ExtensionManifest, InitResult, TimeoutDetail, ToolDecl,
    };
    use serde_json::Value;

    use super::{
        CancellationSignal, EventFence, EventFenceError, ExtensionApplicationError,
        ExtensionBuildId, ExtensionCallError, ExtensionGeneration, ExtensionId, ExtensionInstance,
        ExtensionProcessGeneration, ExtensionRegistry, ExtensionSlot, ExtensionSlotError,
        InvokeError, MAX_CONSECUTIVE_FAILURES, NeverCancelled, RegistrationError,
    };
    use crate::domain::{FileId, RelativePath};
    use crate::ports::ExtensionHostPort;

    // ── Fake ExtensionInstance helpers ─────────────────────────────────────

    fn make_manifest(name: &str, tools: Vec<ToolDecl>, events: Vec<&str>) -> ExtensionManifest {
        use extension_protocol::manifest::{CapabilitiesSection, EventsSection};
        ExtensionManifest {
            name: name.to_owned(),
            version: "0.1.0".to_owned(),
            command: vec!["./stub".to_owned()],
            activation: extension_protocol::Activation::Lazy,
            tools,
            events: EventsSection {
                subscribe: events.into_iter().map(str::to_owned).collect(),
            },
            capabilities: CapabilitiesSection::default(),
            reload: extension_protocol::ReloadPolicy::Unsupported,
        }
    }

    fn make_tool(name: &str) -> ToolDecl {
        ToolDecl {
            name: name.to_owned(),
            description: format!("Tool {name}"),
            schema_json: "{}".to_owned(),
        }
    }

    fn file_id() -> FileId {
        FileId::new_for_testing(0, 0)
    }

    fn file_path(s: &str) -> RelativePath {
        RelativePath::new(s)
    }

    fn timeout_fault() -> ExtensionFault {
        ExtensionFault::Timeout {
            detail: TimeoutDetail {
                operation: "invokeTool".to_owned(),
                layer: "host".to_owned(),
                budget_ms: 250,
            },
        }
    }

    fn crash_fault() -> ExtensionFault {
        ExtensionFault::Crashed { code: Some(1) }
    }

    fn build_id(byte: u8) -> ExtensionBuildId {
        ExtensionBuildId::from_digest([byte; 32])
    }

    fn generation(name: &str, tool: &str, process_generation: u64) -> ExtensionGeneration {
        ExtensionGeneration::new(
            Box::new(TaggedExtension {
                manifest: make_manifest(name, vec![make_tool(tool)], vec![]),
                tag: format!("{name}@{process_generation}"),
            }),
            build_id(process_generation as u8),
            ExtensionProcessGeneration::new(process_generation),
        )
    }

    fn changed_event(sequence: u64) -> Event {
        Event::FileChanged {
            file_id: sequence,
            path: format!("src/{sequence}.rs"),
        }
    }

    struct ObservedCancellation {
        cancelled: AtomicBool,
        observed: Mutex<Option<mpsc::Sender<()>>>,
    }

    impl ObservedCancellation {
        fn new(observed: mpsc::Sender<()>) -> Self {
            Self {
                cancelled: AtomicBool::new(false),
                observed: Mutex::new(Some(observed)),
            }
        }

        fn cancel(&self) {
            self.cancelled.store(true, Ordering::SeqCst);
        }
    }

    impl CancellationSignal for ObservedCancellation {
        fn is_cancelled(&self) -> bool {
            if let Some(observed) = self.observed.lock().unwrap().take() {
                let _ = observed.send(());
            }
            self.cancelled.load(Ordering::SeqCst)
        }
    }

    struct ContractSourceExtension {
        routing_manifest: ExtensionManifest,
        source_manifest: ExtensionManifest,
        source_result: InitResult,
    }

    impl ExtensionInstance for ContractSourceExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.routing_manifest
        }

        fn initialized_contract_source(&self) -> Option<(ExtensionManifest, InitResult)> {
            Some((self.source_manifest.clone(), self.source_result.clone()))
        }

        fn call_tool(
            &mut self,
            _name: &str,
            params: Value,
            _cancellation: &dyn CancellationSignal,
        ) -> Result<Value, ExtensionCallError> {
            Ok(params)
        }

        fn deliver_event(&mut self, _event: Event) -> Result<(), ExtensionFault> {
            Ok(())
        }

        fn shutdown(&mut self) {}
    }

    struct DeadlineShutdownExtension {
        manifest: ExtensionManifest,
        calls: Arc<Mutex<Vec<Instant>>>,
        fault: ExtensionFault,
    }

    impl ExtensionInstance for DeadlineShutdownExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn call_tool(
            &mut self,
            _name: &str,
            params: Value,
            _cancellation: &dyn CancellationSignal,
        ) -> Result<Value, ExtensionCallError> {
            Ok(params)
        }

        fn deliver_event(&mut self, _event: Event) -> Result<(), ExtensionFault> {
            Ok(())
        }

        fn shutdown(&mut self) {
            panic!("shutdown_until must use the deadline-aware operation")
        }

        fn shutdown_until(&mut self, deadline: Instant) -> Result<(), ExtensionFault> {
            self.calls.lock().unwrap().push(deadline);
            Err(self.fault.clone())
        }
    }

    struct BlockingExtension {
        manifest: ExtensionManifest,
        calls: Arc<AtomicUsize>,
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    }

    impl ExtensionInstance for BlockingExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn call_tool(
            &mut self,
            _name: &str,
            _params: Value,
            _cancellation: &dyn CancellationSignal,
        ) -> Result<Value, ExtensionCallError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call == 1 {
                self.entered.send(()).unwrap();
                self.release.recv().unwrap();
            }
            Ok(Value::String(self.manifest.name.clone()))
        }

        fn deliver_event(&mut self, _event: Event) -> Result<(), ExtensionFault> {
            Ok(())
        }

        fn shutdown(&mut self) {}
    }

    struct CountingExtension {
        manifest: ExtensionManifest,
        calls: Arc<AtomicUsize>,
    }

    impl ExtensionInstance for CountingExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn call_tool(
            &mut self,
            _name: &str,
            _params: Value,
            _cancellation: &dyn CancellationSignal,
        ) -> Result<Value, ExtensionCallError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Value::String(self.manifest.name.clone()))
        }

        fn deliver_event(&mut self, _event: Event) -> Result<(), ExtensionFault> {
            Ok(())
        }

        fn shutdown(&mut self) {}
    }

    /// A callback fake which probes both routing and admission from another
    /// thread. A retained registry or slot guard would keep that probe from
    /// completing before this callback returns.
    struct ReentrantExtension {
        manifest: ExtensionManifest,
        registry: Arc<Mutex<Option<Arc<ExtensionRegistry>>>>,
        slot: Arc<Mutex<Option<Arc<ExtensionSlot>>>>,
    }

    impl ExtensionInstance for ReentrantExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn call_tool(
            &mut self,
            _name: &str,
            _params: Value,
            _cancellation: &dyn CancellationSignal,
        ) -> Result<Value, ExtensionCallError> {
            let registry = self
                .registry
                .lock()
                .unwrap()
                .as_ref()
                .expect("test installs the registry before invocation")
                .clone();
            let slot = self
                .slot
                .lock()
                .unwrap()
                .as_ref()
                .expect("test installs the selected slot before invocation")
                .clone();
            let (probe_tx, probe_rx) = mpsc::channel();
            thread::spawn(move || {
                let resolved_right = registry
                    .resolve_slot_for_tool("tower_right_shared")
                    .is_some();
                let admitted = slot.acquire_call(&NeverCancelled).is_ok();
                let _ = probe_tx.send((resolved_right, admitted));
            });

            match probe_rx.recv_timeout(Duration::from_secs(1)) {
                Ok((true, true)) => Ok(Value::String(self.manifest.name.clone())),
                Ok(_) => Err(ExtensionCallError::Application(ExtensionApplicationError {
                    code: -1,
                    message: "re-entrant registry or slot probe was rejected".to_owned(),
                    data: None,
                })),
                Err(_) => Err(ExtensionCallError::Application(ExtensionApplicationError {
                    code: -1,
                    message: "registry or slot guard reached child callback".to_owned(),
                    data: None,
                })),
            }
        }

        fn deliver_event(&mut self, _event: Event) -> Result<(), ExtensionFault> {
            Ok(())
        }

        fn shutdown(&mut self) {}
    }

    struct TaggedExtension {
        manifest: ExtensionManifest,
        tag: String,
    }

    impl ExtensionInstance for TaggedExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn call_tool(
            &mut self,
            _name: &str,
            _params: Value,
            _cancellation: &dyn CancellationSignal,
        ) -> Result<Value, ExtensionCallError> {
            Ok(Value::String(self.tag.clone()))
        }

        fn deliver_event(&mut self, _event: Event) -> Result<(), ExtensionFault> {
            Ok(())
        }

        fn shutdown(&mut self) {}
    }

    #[test]
    fn extension_generation_exposes_raw_initialized_contract() {
        let routing_manifest = make_manifest("raw", vec![make_tool("allowed")], vec![]);
        let mut source_manifest = routing_manifest.clone();
        source_manifest.tools.push(make_tool("unfiltered"));
        let source_result = InitResult {
            tools: vec![make_tool("allowed"), make_tool("unfiltered")],
            events: vec!["event/fileIndexed".to_owned()],
            capabilities: vec![Capability::ReadFile],
        };
        let generation = ExtensionGeneration::new(
            Box::new(ContractSourceExtension {
                routing_manifest,
                source_manifest: source_manifest.clone(),
                source_result: source_result.clone(),
            }),
            build_id(0xab),
            ExtensionProcessGeneration::new(7),
        );

        assert_eq!(
            generation.contract_source(),
            Some((source_manifest, source_result))
        );
        assert_eq!(
            generation.build_id().as_str(),
            "abababababababababababababababababababababababababababababababab"
        );
        assert_eq!(
            format!("{:?}", generation.build_id()),
            generation.build_id().as_str()
        );
        assert_eq!(generation.generation().get(), 7);
    }

    #[test]
    fn extension_generation_shutdown_uses_the_owned_instance_once() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let fault = ExtensionFault::ProtocolError {
            message: "shutdown rejected".to_owned(),
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        let generation = ExtensionGeneration::new(
            Box::new(DeadlineShutdownExtension {
                manifest: make_manifest("shutdown", vec![], vec![]),
                calls: Arc::clone(&calls),
                fault: fault.clone(),
            }),
            build_id(1),
            ExtensionProcessGeneration::new(1),
        );

        assert_eq!(generation.shutdown_until(deadline), Err(fault));
        assert_eq!(*calls.lock().unwrap(), vec![deadline]);
    }

    #[test]
    fn buffered_events_cross_activation_fence_once() {
        let candidate = ExtensionProcessGeneration::new(2);
        let mut fence = EventFence::new();
        fence
            .arm(candidate, 10, NonZeroUsize::new(2).unwrap())
            .unwrap();

        fence.accept(candidate, 10, changed_event(10)).unwrap();
        fence.accept(candidate, 11, changed_event(11)).unwrap();
        fence.accept(candidate, 12, changed_event(12)).unwrap();
        assert_eq!(
            fence.accept(candidate, 13, changed_event(13)),
            Err(EventFenceError::CapacityExceeded)
        );
        assert_eq!(
            fence.take_buffered(candidate).unwrap(),
            vec![(11, changed_event(11)), (12, changed_event(12))]
        );
        assert!(fence.take_buffered(candidate).unwrap().is_empty());
    }

    #[test]
    fn event_fence_operations_return_exact_typed_errors() {
        let candidate = ExtensionProcessGeneration::new(4);
        let other = ExtensionProcessGeneration::new(5);
        let mut fence = EventFence::new();
        fence
            .arm(candidate, 20, NonZeroUsize::new(1).unwrap())
            .unwrap();

        assert_eq!(
            fence.arm(candidate, 20, NonZeroUsize::new(1).unwrap()),
            Err(EventFenceError::AlreadyArmed)
        );
        assert_eq!(
            fence.accept(other, 21, changed_event(21)),
            Err(EventFenceError::GenerationMismatch)
        );
        assert_eq!(
            fence.take_buffered(other),
            Err(EventFenceError::GenerationMismatch)
        );
        assert_eq!(
            fence.cancel(other),
            Err(EventFenceError::GenerationMismatch)
        );
        fence.accept(candidate, 21, changed_event(21)).unwrap();
        assert_eq!(
            fence.accept(candidate, 22, changed_event(22)),
            Err(EventFenceError::CapacityExceeded)
        );
        assert_eq!(
            fence.take_buffered(candidate).unwrap(),
            vec![(21, changed_event(21))]
        );
        fence.accept(candidate, 23, changed_event(23)).unwrap();
        fence.cancel(candidate).unwrap();
        assert_eq!(
            fence.accept(candidate, 24, changed_event(24)),
            Err(EventFenceError::Cancelled)
        );
        assert_eq!(
            fence.take_buffered(candidate),
            Err(EventFenceError::Cancelled)
        );
    }

    #[test]
    fn legacy_registration_remains_routable_but_not_reloadable() {
        let mut registry = ExtensionRegistry::new();
        registry
            .register(Box::new(IdentifyingExtension::new(
                "legacy",
                vec![make_tool("inspect")],
            )))
            .unwrap();
        registry
            .register_generation(generation("reloadable", "inspect", 9))
            .unwrap();

        assert_eq!(
            registry.invoke_extension(
                &ExtensionId::new("legacy"),
                "inspect",
                Value::Null,
                &NeverCancelled,
            ),
            Ok(Value::String("legacy".to_owned()))
        );
        assert!(
            ExtensionHostPort::extension_slot(&registry, &ExtensionId::new("legacy")).is_none()
        );

        let (owner, slot, local_name) = registry
            .resolve_slot_for_tool("tower_reloadable_inspect")
            .expect("metadata-bearing route must resolve");
        assert_eq!(owner, ExtensionId::new("reloadable"));
        assert_eq!(local_name, "inspect");
        assert!(Arc::ptr_eq(
            &slot,
            &ExtensionHostPort::extension_slot(&registry, &owner).unwrap()
        ));
        let token = slot
            .try_begin_reload(ExtensionProcessGeneration::new(9))
            .unwrap();
        slot.abort_reload(token);
    }

    #[test]
    fn routing_generation_rejects_late_process_messages() {
        let mut registry = ExtensionRegistry::new();
        registry
            .register_generation(generation("worker", "run", 1))
            .unwrap();
        let (_, slot, _) = registry
            .resolve_slot_for_tool("tower_worker_run")
            .expect("reloadable route must resolve");
        let token = slot
            .try_begin_reload(ExtensionProcessGeneration::new(1))
            .unwrap();
        slot.pause_admission(&token).unwrap();
        slot.wait_for_drain(
            &token,
            Instant::now() + Duration::from_secs(1),
            &NeverCancelled,
        )
        .unwrap();
        let retired = match slot.commit_generation(token, generation("worker", "run", 2)) {
            Ok(retired) => retired,
            Err(_) => panic!("candidate generation must commit"),
        };

        assert_eq!(retired.generation(), ExtensionProcessGeneration::new(1));
        assert_eq!(retired.build_id(), &build_id(1));
        assert_eq!(
            registry.invoke_extension(
                &ExtensionId::new("worker"),
                "run",
                Value::Null,
                &NeverCancelled,
            ),
            Ok(Value::String("worker@2".to_owned()))
        );
        let mut fence = EventFence::new();
        fence
            .arm(
                ExtensionProcessGeneration::new(2),
                0,
                NonZeroUsize::new(1).unwrap(),
            )
            .unwrap();
        assert_eq!(
            fence.accept(
                retired.generation(),
                1,
                Event::FileIndexed {
                    file_id: 1,
                    path: "late.rs".to_owned(),
                },
            ),
            Err(EventFenceError::GenerationMismatch)
        );
    }

    #[test]
    fn reload_aborts_when_active_calls_do_not_drain() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut registry = ExtensionRegistry::new();
        registry
            .register_generation(ExtensionGeneration::new(
                Box::new(BlockingExtension {
                    manifest: make_manifest("blocking", vec![make_tool("run")], vec![]),
                    calls: Arc::clone(&calls),
                    entered: entered_tx,
                    release: release_rx,
                }),
                build_id(1),
                ExtensionProcessGeneration::new(1),
            ))
            .unwrap();
        let registry = Arc::new(registry);
        let running_registry = Arc::clone(&registry);
        let running = thread::spawn(move || {
            running_registry.invoke_extension(
                &ExtensionId::new("blocking"),
                "run",
                Value::Null,
                &NeverCancelled,
            )
        });
        entered_rx.recv().unwrap();

        let slot =
            ExtensionHostPort::extension_slot(&*registry, &ExtensionId::new("blocking")).unwrap();
        let token = slot
            .try_begin_reload(ExtensionProcessGeneration::new(1))
            .unwrap();
        slot.pause_admission(&token).unwrap();
        assert_eq!(
            slot.wait_for_drain(&token, Instant::now(), &NeverCancelled),
            Err(ExtensionSlotError::DrainDeadlineExceeded)
        );
        slot.abort_reload(token);
        release_tx.send(()).unwrap();
        assert_eq!(
            running.join().unwrap(),
            Ok(Value::String("blocking".to_owned()))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            registry.invoke_extension(
                &ExtensionId::new("blocking"),
                "run",
                Value::Null,
                &NeverCancelled,
            ),
            Ok(Value::String("blocking".to_owned()))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn cancelled_queued_call_is_not_dispatched() {
        let calls = Arc::new(AtomicUsize::new(0));
        let candidate_calls = Arc::new(AtomicUsize::new(0));
        let mut registry = ExtensionRegistry::new();
        registry
            .register_generation(ExtensionGeneration::new(
                Box::new(CountingExtension {
                    manifest: make_manifest("queued", vec![make_tool("run")], vec![]),
                    calls: Arc::clone(&calls),
                }),
                build_id(1),
                ExtensionProcessGeneration::new(1),
            ))
            .unwrap();
        let registry = Arc::new(registry);
        let slot =
            ExtensionHostPort::extension_slot(&*registry, &ExtensionId::new("queued")).unwrap();
        let token = slot
            .try_begin_reload(ExtensionProcessGeneration::new(1))
            .unwrap();
        slot.pause_admission(&token).unwrap();
        let (observed_tx, observed_rx) = mpsc::channel();
        let cancellation = Arc::new(ObservedCancellation::new(observed_tx));
        let queued_registry = Arc::clone(&registry);
        let queued_cancellation = Arc::clone(&cancellation);
        let queued = thread::spawn(move || {
            queued_registry.invoke_extension(
                &ExtensionId::new("queued"),
                "run",
                Value::Null,
                queued_cancellation.as_ref(),
            )
        });
        observed_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        cancellation.cancel();
        slot.abort_reload(token);

        assert_eq!(queued.join().unwrap(), Err(InvokeError::Cancelled));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let replacement = ExtensionGeneration::new(
            Box::new(CountingExtension {
                manifest: make_manifest("queued", vec![make_tool("run")], vec![]),
                calls: Arc::clone(&candidate_calls),
            }),
            build_id(2),
            ExtensionProcessGeneration::new(2),
        );
        let replacement_token = slot
            .try_begin_reload(ExtensionProcessGeneration::new(1))
            .unwrap();
        slot.pause_admission(&replacement_token).unwrap();
        slot.wait_for_drain(
            &replacement_token,
            Instant::now() + Duration::from_secs(1),
            &NeverCancelled,
        )
        .unwrap();
        match slot.commit_generation(replacement_token, replacement) {
            Ok(_) => {}
            Err(_) => panic!("replacement generation must commit"),
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(candidate_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn identity_safe_slot_lookup_releases_registry_lock_before_waiting() {
        let right_calls = Arc::new(AtomicUsize::new(0));
        let callback_registry = Arc::new(Mutex::new(None));
        let callback_slot = Arc::new(Mutex::new(None));
        let mut registry = ExtensionRegistry::new();
        registry
            .register_generation(ExtensionGeneration::new(
                Box::new(ReentrantExtension {
                    manifest: make_manifest("left", vec![make_tool("shared")], vec![]),
                    registry: Arc::clone(&callback_registry),
                    slot: Arc::clone(&callback_slot),
                }),
                build_id(1),
                ExtensionProcessGeneration::new(1),
            ))
            .unwrap();
        registry
            .register_generation(ExtensionGeneration::new(
                Box::new(CountingExtension {
                    manifest: make_manifest("right", vec![make_tool("shared")], vec![]),
                    calls: Arc::clone(&right_calls),
                }),
                build_id(2),
                ExtensionProcessGeneration::new(2),
            ))
            .unwrap();
        let registry = Arc::new(registry);
        let (owner, left_slot, local_name) = registry
            .resolve_slot_for_tool("tower_left_shared")
            .expect("left namespaced route must resolve");
        assert_eq!(owner, ExtensionId::new("left"));
        assert_eq!(local_name, "shared");
        *callback_registry.lock().unwrap() = Some(Arc::clone(&registry));
        *callback_slot.lock().unwrap() = Some(Arc::clone(&left_slot));
        let token = left_slot
            .try_begin_reload(ExtensionProcessGeneration::new(1))
            .unwrap();
        left_slot.pause_admission(&token).unwrap();
        let (observed_tx, observed_rx) = mpsc::channel();
        let cancellation = Arc::new(ObservedCancellation::new(observed_tx));
        let waiting_registry = Arc::clone(&registry);
        let waiting_cancellation = Arc::clone(&cancellation);
        let waiting = thread::spawn(move || {
            waiting_registry.invoke_extension(
                &ExtensionId::new("left"),
                "shared",
                Value::Null,
                waiting_cancellation.as_ref(),
            )
        });
        observed_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        assert_eq!(
            registry.invoke_extension(
                &ExtensionId::new("right"),
                "shared",
                Value::Null,
                &NeverCancelled,
            ),
            Ok(Value::String("right".to_owned()))
        );
        cancellation.cancel();
        left_slot.abort_reload(token);
        assert_eq!(waiting.join().unwrap(), Err(InvokeError::Cancelled));
        assert_eq!(right_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            registry.invoke_extension(
                &ExtensionId::new("left"),
                "shared",
                Value::Null,
                &NeverCancelled,
            ),
            Ok(Value::String("left".to_owned()))
        );
    }

    #[test]
    fn reload_admission_operations_return_exact_typed_errors() {
        let mut registry = ExtensionRegistry::new();
        registry
            .register_generation(generation("active", "run", 1))
            .unwrap();
        let active =
            ExtensionHostPort::extension_slot(&registry, &ExtensionId::new("active")).unwrap();
        let active_token = active
            .try_begin_reload(ExtensionProcessGeneration::new(1))
            .unwrap();
        assert!(matches!(
            active.try_begin_reload(ExtensionProcessGeneration::new(1)),
            Err(ExtensionSlotError::ReloadInProgress)
        ));
        active.pause_admission(&active_token).unwrap();
        let (observed_tx, observed_rx) = mpsc::channel();
        let cancellation = Arc::new(ObservedCancellation::new(observed_tx));
        let waiting_slot = Arc::clone(&active);
        let waiting_cancellation = Arc::clone(&cancellation);
        let waiting =
            thread::spawn(move || waiting_slot.acquire_call(waiting_cancellation.as_ref()));
        observed_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        cancellation.cancel();
        active.abort_reload(active_token);
        assert!(matches!(
            waiting.join().unwrap(),
            Err(ExtensionSlotError::Cancelled)
        ));

        let lease = active.acquire_call(&NeverCancelled).unwrap();
        let drain_token = active
            .try_begin_reload(ExtensionProcessGeneration::new(1))
            .unwrap();
        active.pause_admission(&drain_token).unwrap();
        assert_eq!(
            active.wait_for_drain(&drain_token, Instant::now(), &NeverCancelled),
            Err(ExtensionSlotError::DrainDeadlineExceeded)
        );
        drop(lease);
        active.abort_reload(drain_token);

        let in_flight = active.acquire_call(&NeverCancelled).unwrap();
        let changed_token = active
            .try_begin_reload(ExtensionProcessGeneration::new(1))
            .unwrap();
        active.pause_admission(&changed_token).unwrap();
        let (paused_tx, paused_rx) = mpsc::channel();
        let paused_cancellation = Arc::new(ObservedCancellation::new(paused_tx));
        let waiting_slot = Arc::clone(&active);
        let waiting_cancellation = Arc::clone(&paused_cancellation);
        let paused_waiter =
            thread::spawn(move || waiting_slot.acquire_call(waiting_cancellation.as_ref()));
        paused_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let candidate = generation("active", "run", 2);
        let candidate_instance = candidate.routing_instance();
        let failure = match active.commit_generation(changed_token, candidate) {
            Ok(_) => panic!("active calls must reject the candidate"),
            Err(failure) => failure,
        };
        let (error, recovered) = failure.into_parts();
        assert_eq!(error, ExtensionSlotError::GenerationChanged);
        assert_eq!(recovered.generation(), ExtensionProcessGeneration::new(2));
        assert!(Arc::ptr_eq(
            &candidate_instance,
            &recovered.routing_instance(),
        ));
        let resumed = paused_waiter
            .join()
            .unwrap()
            .expect("failed commit must release its paused waiter");
        let resumed_instance = resumed.routing_instance();
        assert_eq!(
            resumed_instance
                .lock()
                .unwrap()
                .call_tool("run", Value::Null, &NeverCancelled),
            Ok(Value::String("active@1".to_owned()))
        );
        drop(resumed);
        drop(in_flight);

        active.stop();
        assert!(matches!(
            active.try_begin_reload(ExtensionProcessGeneration::new(1)),
            Err(ExtensionSlotError::Stopping)
        ));
        assert!(matches!(
            active.acquire_call(&NeverCancelled),
            Err(ExtensionSlotError::Stopping)
        ));

        let mut quarantined_registry = ExtensionRegistry::new();
        quarantined_registry
            .register_generation(ExtensionGeneration::new(
                Box::new(CountingFaultExtension::new(
                    "quarantined",
                    vec![make_tool("run")],
                    MAX_CONSECUTIVE_FAILURES,
                )),
                build_id(3),
                ExtensionProcessGeneration::new(3),
            ))
            .unwrap();
        for _ in 0..MAX_CONSECUTIVE_FAILURES {
            assert_eq!(
                quarantined_registry.invoke_extension(
                    &ExtensionId::new("quarantined"),
                    "run",
                    Value::Null,
                    &NeverCancelled,
                ),
                Err(InvokeError::Fault(crash_fault()))
            );
        }
        let quarantined = ExtensionHostPort::extension_slot(
            &quarantined_registry,
            &ExtensionId::new("quarantined"),
        )
        .unwrap();
        assert!(matches!(
            quarantined.try_begin_reload(ExtensionProcessGeneration::new(3)),
            Err(ExtensionSlotError::Quarantined)
        ));
    }

    #[test]
    fn failed_commit_does_not_cancel_another_slots_reload() {
        let slot_a = Arc::new(ExtensionSlot::new(generation("a", "run", 1)));
        let slot_b = Arc::new(ExtensionSlot::new(generation("b", "run", 1)));
        let token_a = slot_a
            .try_begin_reload(ExtensionProcessGeneration::new(1))
            .unwrap();
        let token_b = slot_b
            .try_begin_reload(ExtensionProcessGeneration::new(1))
            .unwrap();
        slot_a.pause_admission(&token_a).unwrap();
        slot_b.pause_admission(&token_b).unwrap();

        let (observed_tx, observed_rx) = mpsc::channel();
        let cancellation = Arc::new(ObservedCancellation::new(observed_tx));
        let waiting_slot = Arc::clone(&slot_b);
        let waiting_cancellation = Arc::clone(&cancellation);
        let waiter =
            thread::spawn(move || waiting_slot.acquire_call(waiting_cancellation.as_ref()));
        observed_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        let candidate = generation("b", "run", 2);
        let failure = match slot_b.commit_generation(token_a, candidate) {
            Ok(_) => panic!("a token from another slot must be rejected"),
            Err(failure) => failure,
        };
        let (error, recovered) = failure.into_parts();
        assert_eq!(error, ExtensionSlotError::GenerationChanged);
        assert_eq!(recovered.generation(), ExtensionProcessGeneration::new(2));
        {
            let state = slot_b.shared.state.lock().unwrap();
            assert_eq!(state.active_calls, 0);
            assert!(state.reload.as_ref().is_some_and(|reload| reload.paused));
            assert_eq!(
                state.current.generation(),
                ExtensionProcessGeneration::new(1)
            );
        }

        cancellation.cancel();
        assert!(matches!(
            waiter.join().unwrap(),
            Err(ExtensionSlotError::Cancelled)
        ));
        slot_b.abort_reload(token_b);
        slot_a.stop();
    }

    #[test]
    fn stopped_slot_rejects_supervised_generation() {
        let slot = ExtensionSlot::new(generation("active", "run", 1));
        slot.stop();

        let failure = match slot.supervise_generation(
            ExtensionProcessGeneration::new(1),
            generation("replacement", "run", 2),
        ) {
            Ok(_) => panic!("a stopped slot must not publish a supervised replacement"),
            Err(failure) => failure,
        };
        let (error, replacement) = failure.into_parts();

        assert_eq!(error, ExtensionSlotError::Stopping);
        assert_eq!(replacement.generation(), ExtensionProcessGeneration::new(2));
        assert!(matches!(
            slot.acquire_call(&NeverCancelled),
            Err(ExtensionSlotError::Stopping)
        ));
    }

    #[test]
    fn f008_error_types_are_neutral_and_convert_faults() {
        fn assert_error_traits<T: std::error::Error + Clone + PartialEq + std::fmt::Debug>() {}

        assert_error_traits::<ExtensionApplicationError>();
        assert_error_traits::<ExtensionCallError>();

        let fault = timeout_fault();
        let converted = ExtensionCallError::from(fault.clone());

        assert_eq!(converted, ExtensionCallError::Fault(fault));
        assert_eq!(converted.to_string(), timeout_fault().to_string());
    }

    #[test]
    fn f008_error_types_retain_code_message_and_some_or_none_data_across_distinct_branches() {
        let with_data = ExtensionApplicationError {
            code: -32_001,
            message: "rename rejected".to_owned(),
            data: Some(serde_json::json!({"reason": "not renameable"})),
        };
        let without_data = ExtensionApplicationError {
            code: 42,
            message: "application failure".to_owned(),
            data: None,
        };

        assert_eq!(with_data.code, -32_001);
        assert_eq!(with_data.message, "rename rejected");
        assert_eq!(
            with_data.data,
            Some(serde_json::json!({"reason": "not renameable"}))
        );
        assert_eq!(without_data.code, 42);
        assert_eq!(without_data.message, "application failure");
        assert_eq!(without_data.data, None);
        assert_eq!(
            ExtensionCallError::Application(with_data.clone()),
            ExtensionCallError::Application(with_data)
        );
        assert_ne!(
            ExtensionCallError::Application(without_data),
            ExtensionCallError::Fault(timeout_fault())
        );
    }

    #[test]
    fn f008_error_types_expose_migrated_trait_and_retain_existing_invoke_variants() {
        fn call_migrated_trait(
            extension: &mut dyn ExtensionInstance,
        ) -> Result<Value, ExtensionCallError> {
            extension.call_tool("echo", Value::Bool(true), &crate::domain::NeverCancelled)
        }

        let mut extension = RecordingExtension::new("existing", vec![], vec![]);
        assert_eq!(call_migrated_trait(&mut extension), Ok(Value::Bool(true)));
        assert_eq!(
            InvokeError::Fault(timeout_fault()),
            InvokeError::Fault(timeout_fault())
        );
        assert_eq!(
            InvokeError::ToolNotFound("missing".to_owned()),
            InvokeError::ToolNotFound("missing".to_owned())
        );
    }

    // ── RecordingExtension: records every deliver_event call ──────────────

    /// A fake `ExtensionInstance` that records every `deliver_event` call and
    /// always succeeds.
    struct RecordingExtension {
        manifest: ExtensionManifest,
        delivered: Arc<Mutex<Vec<Event>>>,
    }

    impl RecordingExtension {
        fn new(name: &str, tools: Vec<ToolDecl>, events: Vec<&str>) -> Self {
            Self {
                manifest: make_manifest(name, tools, events),
                delivered: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl ExtensionInstance for RecordingExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn call_tool(
            &mut self,
            _name: &str,
            params: Value,
            _: &dyn crate::domain::CancellationSignal,
        ) -> Result<Value, ExtensionCallError> {
            // Echo params back as the result.
            Ok(params)
        }

        fn deliver_event(&mut self, event: Event) -> Result<(), ExtensionFault> {
            self.delivered.lock().unwrap().push(event);
            Ok(())
        }

        fn shutdown(&mut self) {}
    }

    // ── FailingExtension: always returns a fault ─────────────────────────

    struct FailingExtension {
        manifest: ExtensionManifest,
    }

    impl FailingExtension {
        fn new(name: &str, events: Vec<&str>) -> Self {
            Self {
                manifest: make_manifest(name, vec![], events),
            }
        }
    }

    impl ExtensionInstance for FailingExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn call_tool(
            &mut self,
            _name: &str,
            _params: Value,
            _: &dyn crate::domain::CancellationSignal,
        ) -> Result<Value, ExtensionCallError> {
            Err(ExtensionFault::Crashed { code: Some(1) }.into())
        }

        fn deliver_event(&mut self, _event: Event) -> Result<(), ExtensionFault> {
            Err(ExtensionFault::Crashed { code: Some(1) })
        }

        fn shutdown(&mut self) {}
    }

    // ── IdentifyingExtension: call_tool returns the extension's name ──────

    struct IdentifyingExtension {
        manifest: ExtensionManifest,
    }

    impl IdentifyingExtension {
        fn new(name: &str, tools: Vec<ToolDecl>) -> Self {
            Self {
                manifest: make_manifest(name, tools, vec![]),
            }
        }
    }

    impl ExtensionInstance for IdentifyingExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn call_tool(
            &mut self,
            name: &str,
            _params: Value,
            _: &dyn crate::domain::CancellationSignal,
        ) -> Result<Value, ExtensionCallError> {
            if self.manifest.tools.iter().any(|t| t.name == name) {
                Ok(Value::String(self.manifest.name.clone()))
            } else {
                Err(ExtensionFault::ProtocolError {
                    message: format!("tool not found: {name}"),
                }
                .into())
            }
        }

        fn deliver_event(&mut self, _event: Event) -> Result<(), ExtensionFault> {
            Ok(())
        }

        fn shutdown(&mut self) {}
    }

    // ── CountingFaultExtension: faults on the first N calls ──────────────

    /// An `ExtensionInstance` that faults for its first `fault_count` `call_tool`
    /// invocations, then succeeds. Used to test quarantine reset.
    struct CountingFaultExtension {
        manifest: ExtensionManifest,
        remaining_faults: u32,
        fault: ExtensionFault,
    }

    impl CountingFaultExtension {
        fn new(name: &str, tools: Vec<ToolDecl>, fault_count: u32) -> Self {
            Self {
                manifest: make_manifest(name, tools, vec![]),
                remaining_faults: fault_count,
                fault: ExtensionFault::Crashed { code: Some(1) },
            }
        }

        fn timing_out(name: &str, tools: Vec<ToolDecl>, fault_count: u32) -> Self {
            Self {
                manifest: make_manifest(name, tools, vec![]),
                remaining_faults: fault_count,
                fault: timeout_fault(),
            }
        }
    }

    impl ExtensionInstance for CountingFaultExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn call_tool(
            &mut self,
            _name: &str,
            _params: Value,
            _: &dyn crate::domain::CancellationSignal,
        ) -> Result<Value, ExtensionCallError> {
            if self.remaining_faults > 0 {
                self.remaining_faults -= 1;
                Err(self.fault.clone().into())
            } else {
                Ok(Value::Bool(true))
            }
        }

        fn deliver_event(&mut self, _event: Event) -> Result<(), ExtensionFault> {
            Ok(())
        }

        fn shutdown(&mut self) {}
    }

    /// An in-memory extension with a fixed sequence of tool outcomes.
    ///
    /// This lets registry tests drive application errors, genuine faults, and
    /// success through the public `invoke` APIs without inspecting counters.
    struct SequencedExtension {
        manifest: ExtensionManifest,
        outcomes: Vec<Result<Value, ExtensionCallError>>,
    }

    struct CancellationAwareExtension {
        manifest: ExtensionManifest,
    }

    impl ExtensionInstance for CancellationAwareExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn call_tool(
            &mut self,
            _name: &str,
            _params: Value,
            cancellation: &dyn CancellationSignal,
        ) -> Result<Value, ExtensionCallError> {
            if cancellation.is_cancelled() {
                Err(ExtensionCallError::Cancelled)
            } else {
                Err(ExtensionFault::Crashed { code: Some(1) }.into())
            }
        }

        fn deliver_event(&mut self, _event: Event) -> Result<(), ExtensionFault> {
            Ok(())
        }

        fn shutdown(&mut self) {}
    }

    struct CancelledSignal;

    impl CancellationSignal for CancelledSignal {
        fn is_cancelled(&self) -> bool {
            true
        }
    }

    impl SequencedExtension {
        fn new(
            name: &str,
            tools: Vec<ToolDecl>,
            outcomes: Vec<Result<Value, ExtensionCallError>>,
        ) -> Self {
            Self {
                manifest: make_manifest(name, tools, vec![]),
                outcomes,
            }
        }
    }

    impl ExtensionInstance for SequencedExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn call_tool(
            &mut self,
            _name: &str,
            _params: Value,
            _: &dyn crate::domain::CancellationSignal,
        ) -> Result<Value, ExtensionCallError> {
            assert!(
                !self.outcomes.is_empty(),
                "test invoked the extension more times than configured"
            );
            self.outcomes.remove(0)
        }

        fn deliver_event(&mut self, _event: Event) -> Result<(), ExtensionFault> {
            Ok(())
        }

        fn shutdown(&mut self) {}
    }

    // =========================================================================
    // TDD step 1 RED→GREEN: subscribed vs unsubscribed event delivery (AC1)
    // =========================================================================

    /// AC1: An extension subscribed to `event/fileChanged` receives the event;
    /// one subscribed only to `event/fileIndexed` does not.
    #[test]
    fn subscribed_extension_receives_event_unsubscribed_does_not() {
        let subscribed = RecordingExtension::new("sub", vec![], vec!["event/fileChanged"]);
        let subscribed_delivered = Arc::clone(&subscribed.delivered);

        let not_subscribed = RecordingExtension::new("not_sub", vec![], vec!["event/fileIndexed"]);
        let not_subscribed_delivered = Arc::clone(&not_subscribed.delivered);

        let mut registry = ExtensionRegistry::new();
        registry
            .register(Box::new(subscribed))
            .expect("register sub");
        registry
            .register(Box::new(not_subscribed))
            .expect("register not_sub");

        registry.on_file_changed(file_id(), &file_path("src/lib.rs"));

        let sub_calls = subscribed_delivered.lock().unwrap();
        assert_eq!(
            sub_calls.len(),
            1,
            "subscribed extension must receive 1 event"
        );
        assert!(
            matches!(&sub_calls[0], Event::FileChanged { path, .. } if path == "src/lib.rs"),
            "must receive FileChanged with correct path"
        );
        drop(sub_calls);

        let unsub_calls = not_subscribed_delivered.lock().unwrap();
        assert_eq!(
            unsub_calls.len(),
            0,
            "unsubscribed extension must receive 0 events"
        );
    }

    /// AC1 symmetric: `event/fileIndexed` delivered only to subscribed extension.
    #[test]
    fn subscribed_extension_receives_file_indexed_event() {
        let ext = RecordingExtension::new("indexer", vec![], vec!["event/fileIndexed"]);
        let delivered = Arc::clone(&ext.delivered);

        let mut registry = ExtensionRegistry::new();
        registry.register(Box::new(ext)).expect("register");

        registry.on_file_indexed(file_id(), &file_path("src/main.rs"));

        let calls = delivered.lock().unwrap();
        assert_eq!(calls.len(), 1, "must receive 1 fileIndexed event");
        assert!(
            matches!(&calls[0], Event::FileIndexed { path, .. } if path == "src/main.rs"),
            "event must be FileIndexed with correct path"
        );
    }

    /// Both event kinds delivered when subscribed to both.
    #[test]
    fn extension_subscribed_to_both_events_receives_both() {
        let ext = RecordingExtension::new(
            "dual",
            vec![],
            vec!["event/fileIndexed", "event/fileChanged"],
        );
        let delivered = Arc::clone(&ext.delivered);

        let mut registry = ExtensionRegistry::new();
        registry.register(Box::new(ext)).expect("register");

        registry.on_file_indexed(file_id(), &file_path("a.rs"));
        registry.on_file_changed(file_id(), &file_path("b.rs"));

        let calls = delivered.lock().unwrap();
        assert_eq!(calls.len(), 2, "must receive 2 events");
        assert!(matches!(&calls[0], Event::FileIndexed { .. }));
        assert!(matches!(&calls[1], Event::FileChanged { .. }));
    }

    // =========================================================================
    // TDD step 3 RED→GREEN: declared_tools namespacing + tool routing (AC2/AC3)
    // =========================================================================

    /// AC2: Two extensions each declaring tools — `declared_tools()` returns
    /// both sets tagged by extension identity.
    #[test]
    fn declared_tools_aggregates_all_extension_tools_with_ids() {
        let ext_a = RecordingExtension::new("ast", vec![make_tool("outline")], vec![]);
        let ext_b = RecordingExtension::new("lsp", vec![make_tool("diagnostics")], vec![]);

        let mut registry = ExtensionRegistry::new();
        registry.register(Box::new(ext_a)).expect("register ast");
        registry.register(Box::new(ext_b)).expect("register lsp");

        let tools = registry.declared_tools();
        assert_eq!(tools.len(), 2, "must aggregate 2 tools total");

        let (id_a, desc_a) = &tools[0];
        assert_eq!(id_a, &ExtensionId::new("ast"));
        assert_eq!(desc_a.name, "outline");

        let (id_b, desc_b) = &tools[1];
        assert_eq!(id_b, &ExtensionId::new("lsp"));
        assert_eq!(desc_b.name, "diagnostics");
    }

    /// An extension with multiple tools contributes all of them.
    #[test]
    fn extension_with_multiple_tools_all_appear_in_declared_tools() {
        let ext = RecordingExtension::new(
            "multi",
            vec![make_tool("tool1"), make_tool("tool2"), make_tool("tool3")],
            vec![],
        );

        let mut registry = ExtensionRegistry::new();
        registry.register(Box::new(ext)).expect("register");

        let tools = registry.declared_tools();
        assert_eq!(tools.len(), 3);
        assert!(tools.iter().all(|(id, _)| id.as_str() == "multi"));
        let names: Vec<&str> = tools.iter().map(|(_, t)| t.name.as_str()).collect();
        assert_eq!(names, ["tool1", "tool2", "tool3"]);
    }

    /// AC3: `invoke` routes to the owning extension and returns its result.
    #[test]
    fn invoke_routes_to_owning_extension_and_returns_result() {
        let ext = IdentifyingExtension::new("ast", vec![make_tool("outline")]);

        let mut registry = ExtensionRegistry::new();
        registry.register(Box::new(ext)).expect("register");

        let result = registry
            .invoke("outline", Value::Null, &crate::domain::NeverCancelled)
            .expect("invoke must succeed");
        assert_eq!(result, Value::String("ast".to_owned()));
    }

    /// AC3 routing: two extensions each owning a different tool — each routes correctly.
    #[test]
    fn invoke_routes_to_correct_extension_among_multiple() {
        let ext_a = IdentifyingExtension::new("ast", vec![make_tool("outline")]);
        let ext_b = IdentifyingExtension::new("lsp", vec![make_tool("diagnostics")]);

        let mut registry = ExtensionRegistry::new();
        registry.register(Box::new(ext_a)).expect("register ast");
        registry.register(Box::new(ext_b)).expect("register lsp");

        let r_a = registry
            .invoke("outline", Value::Null, &crate::domain::NeverCancelled)
            .expect("ast/outline");
        assert_eq!(r_a, Value::String("ast".to_owned()), "must route to ast");

        let r_b = registry
            .invoke("diagnostics", Value::Null, &crate::domain::NeverCancelled)
            .expect("lsp/diagnostics");
        assert_eq!(r_b, Value::String("lsp".to_owned()), "must route to lsp");
    }

    #[test]
    fn invoke_extension_routes_duplicate_local_tool_name_by_extension_id() {
        let ext_a = IdentifyingExtension::new("fmt", vec![make_tool("check")]);
        let ext_b = IdentifyingExtension::new("lint", vec![make_tool("check")]);

        let mut registry = ExtensionRegistry::new();
        registry.register(Box::new(ext_a)).expect("register fmt");
        registry.register(Box::new(ext_b)).expect("register lint");

        let result = registry
            .invoke_extension(
                &ExtensionId::new("lint"),
                "check",
                Value::Null,
                &crate::domain::NeverCancelled,
            )
            .expect("lint/check");

        assert_eq!(result, Value::String("lint".to_owned()));
    }

    #[test]
    fn invoke_extension_rejects_undeclared_tools_without_calling_the_instance() {
        let extension = SequencedExtension::new(
            "ast",
            vec![make_tool("outline")],
            vec![Ok(Value::String("first call".to_owned()))],
        );
        let mut registry = ExtensionRegistry::new();
        registry
            .register(Box::new(extension))
            .expect("register ast");
        for id in ["ast", "missing"] {
            assert_eq!(
                registry.invoke_extension(
                    &ExtensionId::new(id),
                    "undeclared",
                    Value::Null,
                    &crate::domain::NeverCancelled
                ),
                Err(InvokeError::ToolNotFound("undeclared".to_owned()))
            );
        }
        assert_eq!(
            registry.invoke_extension(
                &ExtensionId::new("ast"),
                "outline",
                Value::Null,
                &crate::domain::NeverCancelled
            ),
            Ok(Value::String("first call".to_owned()))
        );
    }

    #[test]
    fn invoke_extension_pins_both_safe_delete_planners_despite_name_collisions() {
        let mut registry = ExtensionRegistry::new();
        registry
            .register(Box::new(SequencedExtension::new(
                "unrelated",
                vec![
                    make_tool("plan_safe_delete_declaration"),
                    make_tool("plan_safe_delete"),
                ],
                vec![],
            )))
            .expect("register collision first");
        for (id, tool) in [
            ("ast", "plan_safe_delete_declaration"),
            ("lsp", "plan_safe_delete"),
        ] {
            registry
                .register(Box::new(IdentifyingExtension::new(
                    id,
                    vec![make_tool(tool)],
                )))
                .expect("register planner");
            let host: &dyn ExtensionHostPort = &registry;
            assert_eq!(
                host.invoke_extension(
                    &ExtensionId::new(id),
                    tool,
                    Value::Null,
                    &crate::domain::NeverCancelled
                ),
                Ok(Value::String(id.to_owned()))
            );
        }
    }

    #[test]
    fn f008_application_error_propagates_unchanged_through_invoke_extension() {
        let application = ExtensionApplicationError {
            code: -32_042,
            message: "rename rejected".to_owned(),
            data: Some(serde_json::json!({"outcome": "not_renameable"})),
        };
        let extension = SequencedExtension::new(
            "lsp",
            vec![make_tool("rename")],
            vec![Err(ExtensionCallError::Application(application.clone()))],
        );
        let mut registry = ExtensionRegistry::new();
        registry
            .register(Box::new(extension))
            .expect("register lsp");

        let error = registry
            .invoke_extension(
                &ExtensionId::new("lsp"),
                "rename",
                Value::Null,
                &crate::domain::NeverCancelled,
            )
            .expect_err("application errors must be returned to the caller");

        assert_eq!(error, InvokeError::Application(application));
    }

    /// Invoking a non-existent tool returns ToolNotFound.
    #[test]
    fn invoke_unknown_tool_returns_tool_not_found() {
        let registry = ExtensionRegistry::new();
        let err = registry
            .invoke("no_such_tool", Value::Null, &crate::domain::NeverCancelled)
            .expect_err("must fail");
        assert!(
            matches!(err, InvokeError::ToolNotFound(ref name) if name == "no_such_tool"),
            "must return ToolNotFound: {err:?}"
        );
    }

    // =========================================================================
    // TDD step 5 RED→GREEN: per-extension error isolation (AC4)
    // =========================================================================

    /// AC4: One extension's `deliver_event` errors — the other still receives
    /// the event (per-extension error isolation, UN1).
    #[test]
    fn failing_extension_does_not_block_other_extensions() {
        let failing = FailingExtension::new("bad_ext", vec!["event/fileChanged"]);
        let good = RecordingExtension::new("good_ext", vec![], vec!["event/fileChanged"]);
        let good_delivered = Arc::clone(&good.delivered);

        let mut registry = ExtensionRegistry::new();
        // Register failing extension first — it must not block the good one.
        registry.register(Box::new(failing)).expect("register bad");
        registry.register(Box::new(good)).expect("register good");

        registry.on_file_changed(file_id(), &file_path("src/lib.rs"));

        let calls = good_delivered.lock().unwrap();
        assert_eq!(
            calls.len(),
            1,
            "good extension must still receive the event"
        );
    }

    /// Symmetrical: failing extension in second position does not block the first.
    #[test]
    fn failing_extension_in_second_position_does_not_block_first() {
        let good = RecordingExtension::new("good_ext", vec![], vec!["event/fileIndexed"]);
        let good_delivered = Arc::clone(&good.delivered);
        let failing = FailingExtension::new("bad_ext", vec!["event/fileIndexed"]);

        let mut registry = ExtensionRegistry::new();
        registry.register(Box::new(good)).expect("register good");
        registry.register(Box::new(failing)).expect("register bad");

        registry.on_file_indexed(file_id(), &file_path("a.rs"));

        let calls = good_delivered.lock().unwrap();
        assert_eq!(calls.len(), 1, "first extension must receive the event");
    }

    // =========================================================================
    // TDD step 7 RED→GREEN: quarantine after 3 faults + counter reset (AC5)
    // =========================================================================

    /// AC5 part 1: After 3 consecutive `call_tool` faults, the 4th call returns
    /// `Quarantined` without invoking the instance.
    #[test]
    fn invoke_quarantines_after_max_consecutive_failures() {
        let ext = CountingFaultExtension::new(
            "flaky",
            vec![make_tool("run")],
            MAX_CONSECUTIVE_FAILURES + 10, // always fault
        );

        let mut registry = ExtensionRegistry::new();
        registry.register(Box::new(ext)).expect("register");

        // First MAX_CONSECUTIVE_FAILURES calls should fault, not return Quarantined yet.
        for i in 0..MAX_CONSECUTIVE_FAILURES {
            let err = registry
                .invoke("run", Value::Null, &crate::domain::NeverCancelled)
                .expect_err(&format!("call {i} must fault"));
            assert_eq!(
                err,
                InvokeError::Fault(ExtensionFault::Crashed { code: Some(1) })
            );
        }

        // The (MAX_CONSECUTIVE_FAILURES + 1)-th call must return Quarantined.
        let err = registry
            .invoke("run", Value::Null, &crate::domain::NeverCancelled)
            .expect_err("quarantined call must fail");
        assert!(
            matches!(err, InvokeError::Fault(ExtensionFault::Quarantined)),
            "must be Quarantined after {MAX_CONSECUTIVE_FAILURES} faults: {err:?}"
        );
    }

    #[test]
    fn configured_timeouts_do_not_add_quarantine_strikes() {
        let ext = CountingFaultExtension::timing_out(
            "slow",
            vec![make_tool("run")],
            MAX_CONSECUTIVE_FAILURES + 1,
        );
        let mut registry = ExtensionRegistry::new();
        registry.register(Box::new(ext)).expect("register");

        for _ in 0..=MAX_CONSECUTIVE_FAILURES {
            assert_eq!(
                registry.invoke("run", Value::Null, &NeverCancelled),
                Err(InvokeError::Fault(timeout_fault()))
            );
        }
    }

    #[test]
    fn cancelled_sidecar_request_does_not_add_a_quarantine_strike() {
        let extension = CancellationAwareExtension {
            manifest: make_manifest("cancellable", vec![make_tool("run")], vec![]),
        };
        let mut registry = ExtensionRegistry::new();
        registry
            .register(Box::new(extension))
            .expect("register cancellable extension");

        for _ in 0..MAX_CONSECUTIVE_FAILURES {
            assert_eq!(
                registry.invoke("run", Value::Null, &CancelledSignal),
                Err(InvokeError::Cancelled)
            );
        }

        assert_eq!(
            registry.invoke("run", Value::Null, &NeverCancelled),
            Err(InvokeError::Fault(ExtensionFault::Crashed {
                code: Some(1)
            }))
        );
        assert_eq!(
            registry.invoke("run", Value::Null, &NeverCancelled),
            Err(InvokeError::Fault(ExtensionFault::Crashed {
                code: Some(1)
            }))
        );
        assert_eq!(
            registry.invoke("run", Value::Null, &NeverCancelled),
            Err(InvokeError::Fault(ExtensionFault::Crashed {
                code: Some(1)
            }))
        );
        assert_eq!(
            registry.invoke("run", Value::Null, &NeverCancelled),
            Err(InvokeError::Fault(ExtensionFault::Quarantined))
        );
    }

    /// A call queued behind the fault that reaches the quarantine threshold
    /// must observe that transition before it can enter the extension.
    #[test]
    fn concurrent_invoke_serializes_quarantine_transition_with_extension_call() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::mpsc;
        use std::thread;

        struct BlockingThresholdExtension {
            manifest: ExtensionManifest,
            calls: Arc<AtomicU32>,
            threshold_entered: mpsc::Sender<()>,
            release_threshold: mpsc::Receiver<()>,
        }

        impl ExtensionInstance for BlockingThresholdExtension {
            fn manifest(&self) -> &ExtensionManifest {
                &self.manifest
            }

            fn call_tool(
                &mut self,
                _name: &str,
                _params: Value,
                _: &dyn crate::domain::CancellationSignal,
            ) -> Result<Value, ExtensionCallError> {
                let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                if call == MAX_CONSECUTIVE_FAILURES {
                    self.threshold_entered
                        .send(())
                        .expect("test must observe threshold call");
                    self.release_threshold
                        .recv()
                        .expect("test must release threshold call");
                }
                Err(crash_fault().into())
            }

            fn deliver_event(&mut self, _event: Event) -> Result<(), ExtensionFault> {
                Ok(())
            }

            fn shutdown(&mut self) {}
        }

        let calls = Arc::new(AtomicU32::new(0));
        let (threshold_entered_tx, threshold_entered_rx) = mpsc::channel();
        let (release_threshold_tx, release_threshold_rx) = mpsc::channel();
        let extension = BlockingThresholdExtension {
            manifest: make_manifest("blocking", vec![make_tool("run")], vec![]),
            calls: Arc::clone(&calls),
            threshold_entered: threshold_entered_tx,
            release_threshold: release_threshold_rx,
        };
        let mut registry = ExtensionRegistry::new();
        registry
            .register(Box::new(extension))
            .expect("register blocking extension");

        for _ in 0..MAX_CONSECUTIVE_FAILURES - 1 {
            assert_eq!(
                registry.invoke("run", Value::Null, &crate::domain::NeverCancelled),
                Err(InvokeError::Fault(crash_fault()))
            );
        }

        let registry = Arc::new(registry);
        let threshold_registry = Arc::clone(&registry);
        let threshold_call = thread::spawn(move || {
            threshold_registry.invoke("run", Value::Null, &crate::domain::NeverCancelled)
        });
        threshold_entered_rx
            .recv()
            .expect("threshold call must enter extension");

        let queued_registry = Arc::clone(&registry);
        let queued_call = thread::spawn(move || {
            queued_registry.invoke("run", Value::Null, &crate::domain::NeverCancelled)
        });
        release_threshold_tx
            .send(())
            .expect("release threshold call");

        assert_eq!(
            threshold_call.join().expect("threshold thread must join"),
            Err(InvokeError::Fault(crash_fault()))
        );
        assert_eq!(
            queued_call.join().expect("queued thread must join"),
            Err(InvokeError::Fault(ExtensionFault::Quarantined))
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            MAX_CONSECUTIVE_FAILURES,
            "queued call must not enter a quarantined extension"
        );
    }

    /// AC5 part 2: A successful call before the limit resets the counter.
    ///
    /// Scenario: 2 faults, 1 success, 2 faults — the extension is NOT quarantined
    /// because the success reset the counter mid-sequence.
    #[test]
    fn successful_call_resets_consecutive_fault_counter() {
        // F, F, OK, F, F, F must not quarantine until the final fault because
        // the successful call resets the pre-existing count.
        let ext = SequencedExtension::new(
            "flaky",
            vec![make_tool("run")],
            vec![
                Err(crash_fault().into()),
                Err(crash_fault().into()),
                Ok(Value::Bool(true)),
                Err(crash_fault().into()),
                Err(crash_fault().into()),
                Err(crash_fault().into()),
            ],
        );

        let mut registry = ExtensionRegistry::new();
        registry.register(Box::new(ext)).expect("register");

        // Calls 0 and 1: genuine faults (counter → 1, → 2).
        for i in 0..2u32 {
            let err = registry
                .invoke("run", Value::Null, &crate::domain::NeverCancelled)
                .expect_err(&format!("call {i} must fault"));
            assert_eq!(err, InvokeError::Fault(crash_fault()));
        }

        // Call 2: success — resets counter to 0.
        let success = registry
            .invoke("run", Value::Null, &crate::domain::NeverCancelled)
            .expect("call 2 must succeed and reset the counter");
        assert_eq!(success, Value::Bool(true));

        // Calls 3 through 5 are genuine faults, not a premature quarantine.
        // The next call confirms the third post-success fault reached the limit.
        for i in 3..6u32 {
            let error = registry
                .invoke("run", Value::Null, &crate::domain::NeverCancelled)
                .expect_err(&format!("call {i} must be a genuine fault"));
            assert_eq!(error, InvokeError::Fault(crash_fault()));
        }
        assert_eq!(
            registry
                .invoke("run", Value::Null, &crate::domain::NeverCancelled)
                .expect_err("call after three post-success faults must quarantine"),
            InvokeError::Fault(ExtensionFault::Quarantined)
        );
    }

    #[test]
    fn f008_application_error_preserves_an_existing_fault_count() {
        let application = ExtensionApplicationError {
            code: -32_043,
            message: "server declined request".to_owned(),
            data: None,
        };
        let ext = SequencedExtension::new(
            "lsp",
            vec![make_tool("references")],
            vec![
                Err(crash_fault().into()),
                Err(ExtensionCallError::Application(application.clone())),
                Err(crash_fault().into()),
                Err(crash_fault().into()),
            ],
        );
        let mut registry = ExtensionRegistry::new();
        registry.register(Box::new(ext)).expect("register lsp");

        assert_eq!(
            registry
                .invoke("references", Value::Null, &crate::domain::NeverCancelled)
                .expect_err("first call must be a genuine fault"),
            InvokeError::Fault(crash_fault())
        );
        assert_eq!(
            registry
                .invoke("references", Value::Null, &crate::domain::NeverCancelled)
                .expect_err("application error must be propagated"),
            InvokeError::Application(application)
        );
        for call in 3..=4 {
            assert_eq!(
                registry
                    .invoke("references", Value::Null, &crate::domain::NeverCancelled)
                    .expect_err(&format!("call {call} must be a genuine fault")),
                InvokeError::Fault(crash_fault())
            );
        }
        assert_eq!(
            registry
                .invoke("references", Value::Null, &crate::domain::NeverCancelled)
                .expect_err("three genuine faults around an application error must quarantine"),
            InvokeError::Fault(ExtensionFault::Quarantined)
        );
    }

    /// AC5 part 3: Event delivery also increments the quarantine counter.
    #[test]
    fn deliver_event_faults_contribute_to_quarantine_counter() {
        let failing = FailingExtension::new("bad", vec!["event/fileChanged"]);
        let good = RecordingExtension::new("good", vec![], vec!["event/fileChanged"]);
        let good_delivered = Arc::clone(&good.delivered);

        let mut registry = ExtensionRegistry::new();
        registry.register(Box::new(failing)).expect("register bad");
        registry.register(Box::new(good)).expect("register good");

        // Deliver MAX_CONSECUTIVE_FAILURES events → bad is quarantined.
        for i in 0..MAX_CONSECUTIVE_FAILURES {
            registry.on_file_changed(file_id(), &file_path(&format!("f{i}.rs")));
        }
        // After quarantine, one more event → bad is skipped; good still gets it.
        registry.on_file_changed(file_id(), &file_path("final.rs"));

        let good_calls = good_delivered.lock().unwrap();
        // good must receive all MAX_CONSECUTIVE_FAILURES + 1 events.
        assert_eq!(
            good_calls.len() as u32,
            MAX_CONSECUTIVE_FAILURES + 1,
            "good extension must receive all events"
        );
    }

    // =========================================================================
    // AC6: No-op when no extensions registered
    // =========================================================================

    /// AC6: Empty registry — events fire without panicking, no errors raised.
    #[test]
    fn empty_registry_events_are_noop() {
        let registry = ExtensionRegistry::new();
        // Must not panic.
        registry.on_file_indexed(file_id(), &file_path("a.rs"));
        registry.on_file_changed(file_id(), &file_path("b.rs"));
        assert!(registry.declared_tools().is_empty());
    }

    /// OP1: Empty registry declared_tools returns empty vec.
    #[test]
    fn empty_registry_declared_tools_is_empty() {
        assert!(ExtensionRegistry::new().declared_tools().is_empty());
    }

    // =========================================================================
    // Registration error cases
    // =========================================================================

    /// Registering two extensions with the same manifest name is rejected.
    #[test]
    fn register_rejects_duplicate_extension_name() {
        let mut registry = ExtensionRegistry::new();
        let first = RecordingExtension::new("ast", vec![make_tool("outline")], vec![]);
        let second = RecordingExtension::new("ast", vec![make_tool("symbols")], vec![]);

        registry
            .register(Box::new(first))
            .expect("first registration");
        let err = registry
            .register(Box::new(second))
            .expect_err("duplicate must fail");
        assert_eq!(err, RegistrationError::DuplicateName("ast".to_owned()));

        // Only the first extension's tools are visible.
        let tools = registry.declared_tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].1.name, "outline");
    }

    // =========================================================================
    // ExtensionId type checks
    // =========================================================================

    #[test]
    fn extension_id_equality_and_display() {
        let id1 = ExtensionId::new("ast");
        let id2 = ExtensionId::new("ast");
        let id3 = ExtensionId::new("lsp");
        assert_eq!(id1, id2);
        assert_ne!(id1, id3);
        assert_eq!(id1.to_string(), "ast");
        assert_eq!(id1.as_str(), "ast");
    }

    // =========================================================================
    // ExtensionHostPort trait object usage (U3: depends only on the trait)
    // =========================================================================

    /// The registry is usable as `&dyn ExtensionHostPort`.
    #[test]
    fn registry_usable_as_dyn_extension_host_port() {
        let registry = ExtensionRegistry::new();
        let port: &dyn ExtensionHostPort = &registry;
        // No-op calls on the trait object must not panic.
        port.on_file_indexed(file_id(), &file_path("x.rs"));
        port.on_file_changed(file_id(), &file_path("y.rs"));
        assert!(port.declared_tools().is_empty());
    }

    // =========================================================================
    // TDD steps 9-10 RED→GREEN: AC6 graceful shutdown (EV2)
    //
    // Spec 25 EV2: "When the engine exits, the host shall request `shutdown`
    // from each running extension, then escalate SIGTERM→SIGKILL on timeout."
    //
    // The domain obligation is: Drop for ExtensionRegistry calls shutdown() on
    // every registered instance.  The SIGTERM/SIGKILL escalation lives in the
    // SidecarHostAdapter (adapters/extension/sidecar.rs) and is the adapter's
    // contract; here we verify the registry's shutdown dispatch.
    // =========================================================================

    /// A fake `ExtensionInstance` that records whether `shutdown()` was called.
    struct ShutdownRecordingExtension {
        manifest: ExtensionManifest,
        /// Shared flag: set to `true` when `shutdown()` is called.
        was_shut_down: Arc<Mutex<bool>>,
    }

    impl ShutdownRecordingExtension {
        fn new(name: &str) -> (Self, Arc<Mutex<bool>>) {
            let flag = Arc::new(Mutex::new(false));
            let ext = Self {
                manifest: make_manifest(name, vec![], vec![]),
                was_shut_down: Arc::clone(&flag),
            };
            (ext, flag)
        }
    }

    impl ExtensionInstance for ShutdownRecordingExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn call_tool(
            &mut self,
            _name: &str,
            _params: Value,
            _: &dyn crate::domain::CancellationSignal,
        ) -> Result<Value, ExtensionCallError> {
            Ok(Value::Null)
        }

        fn deliver_event(&mut self, _event: Event) -> Result<(), ExtensionFault> {
            Ok(())
        }

        fn shutdown(&mut self) {
            *self.was_shut_down.lock().unwrap() = true;
        }
    }

    /// AC6 (EV2): Dropping an `ExtensionRegistry` calls `shutdown()` on every
    /// registered instance — a single instance case.
    #[test]
    fn drop_registry_calls_shutdown_on_registered_instance() {
        let (ext, was_shut_down) = ShutdownRecordingExtension::new("ast");

        {
            let mut registry = ExtensionRegistry::new();
            registry.register(Box::new(ext)).expect("register");
            // registry drops here at end of scope
        }

        assert!(
            *was_shut_down.lock().unwrap(),
            "shutdown() must be called on the instance when the registry is dropped"
        );
    }

    /// AC6 (EV2): Dropping a registry with multiple extensions calls `shutdown()`
    /// on **all** of them — not just the first.
    #[test]
    fn drop_registry_calls_shutdown_on_all_registered_instances() {
        let (ext_a, flag_a) = ShutdownRecordingExtension::new("ast");
        let (ext_b, flag_b) = ShutdownRecordingExtension::new("lsp");
        let (ext_c, flag_c) = ShutdownRecordingExtension::new("formatter");

        {
            let mut registry = ExtensionRegistry::new();
            registry.register(Box::new(ext_a)).expect("register ast");
            registry.register(Box::new(ext_b)).expect("register lsp");
            registry
                .register(Box::new(ext_c))
                .expect("register formatter");
            // registry drops here — must call shutdown() on all three
        }

        assert!(*flag_a.lock().unwrap(), "shutdown() must be called on ast");
        assert!(*flag_b.lock().unwrap(), "shutdown() must be called on lsp");
        assert!(
            *flag_c.lock().unwrap(),
            "shutdown() must be called on formatter"
        );
    }

    /// AC6 (EV2): Empty registry drop is a no-op — must not panic.
    #[test]
    fn drop_empty_registry_is_noop() {
        let registry = ExtensionRegistry::new();
        drop(registry); // must not panic
    }

    // ── Spec 27 TDD: on_file_deleted fan-out ─────────────────────────────────

    /// Spec 27 EV1: An extension subscribed to `event/fileDeleted` receives the
    /// event when `on_file_deleted` is called; one not subscribed does not.
    #[test]
    fn on_file_deleted_fans_out_to_subscribed_only() {
        let subscribed = RecordingExtension::new("lsp", vec![], vec!["event/fileDeleted"]);
        let subscribed_delivered = Arc::clone(&subscribed.delivered);

        let not_subscribed = RecordingExtension::new(
            "ast",
            vec![],
            vec!["event/fileIndexed", "event/fileChanged"],
        );
        let not_subscribed_delivered = Arc::clone(&not_subscribed.delivered);

        let mut registry = ExtensionRegistry::new();
        registry
            .register(Box::new(subscribed))
            .expect("register lsp");
        registry
            .register(Box::new(not_subscribed))
            .expect("register ast");

        registry.on_file_deleted(&file_path("src/lib.rs"));

        let sub_calls = subscribed_delivered.lock().unwrap();
        assert_eq!(
            sub_calls.len(),
            1,
            "subscribed extension must receive 1 FileDeleted event"
        );
        assert!(
            matches!(&sub_calls[0], Event::FileDeleted { path } if path == "src/lib.rs"),
            "must receive FileDeleted with correct path; got: {:?}",
            sub_calls[0]
        );
        drop(sub_calls);

        let unsub_calls = not_subscribed_delivered.lock().unwrap();
        assert_eq!(
            unsub_calls.len(),
            0,
            "unsubscribed extension must NOT receive the event"
        );
    }

    /// Spec 27: `NoOpExtensionHost::on_file_deleted` is a no-op — must not panic.
    #[test]
    fn noop_extension_host_on_file_deleted_is_noop() {
        use crate::ports::NoOpExtensionHost;
        let host = NoOpExtensionHost;
        host.on_file_deleted(&file_path("src/main.rs")); // must not panic
    }
}
