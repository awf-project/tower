mod memory;
mod sled;

pub use memory::{InMemoryWorkspaceEventStore, SystemClock};
#[cfg(feature = "testing")]
pub use sled::SledFailureMode;
pub use sled::SledWorkspaceEventStore;

/// Test-only coordination at the point a store has entered a read critical
/// section.  Production constructors do not install a gate; the adapters use
/// it only to make the contract's reader/writer proof deterministic.
#[cfg(feature = "testing")]
#[derive(Clone, Debug)]
pub struct ReadCriticalSectionGate {
    state: std::sync::Arc<(std::sync::Mutex<ReadGateState>, std::sync::Condvar)>,
}

#[cfg(feature = "testing")]
#[derive(Debug, Default)]
struct ReadGateState {
    entered: usize,
    released: bool,
    target: Option<usize>,
}

#[cfg(feature = "testing")]
impl ReadCriticalSectionGate {
    pub fn new() -> Self {
        Self {
            state: std::sync::Arc::new((
                std::sync::Mutex::new(ReadGateState::default()),
                std::sync::Condvar::new(),
            )),
        }
    }

    pub fn arm(&self, readers: usize) {
        let (state, _) = &*self.state;
        let mut state = state.lock().expect("read gate state");
        state.entered = 0;
        state.released = false;
        state.target = Some(readers);
    }

    /// Observe the readers without releasing them. The caller must call `release`.
    pub fn wait_until_entered(&self, readers: usize, timeout: std::time::Duration) -> bool {
        let (state, changed) = &*self.state;
        let guard = state.lock().expect("read gate state");
        let (guard, _) = changed
            .wait_timeout_while(guard, timeout, |state| state.entered < readers)
            .expect("read gate wait");
        guard.entered >= readers
    }

    pub fn release(&self) {
        let (state, changed) = &*self.state;
        let mut state = state.lock().expect("read gate state");
        state.released = true;
        state.target = None;
        changed.notify_all();
    }

    /// Called after an adapter has taken and released its short read snapshot.
    pub(crate) fn enter_and_wait(&self) {
        let (state, changed) = &*self.state;
        let mut guard = state.lock().expect("read gate state");
        if guard.target.is_none() {
            return;
        }
        guard.entered += 1;
        changed.notify_all();
        while !guard.released {
            guard = changed.wait(guard).expect("read gate wait");
        }
    }
}

#[cfg(feature = "testing")]
impl Default for ReadCriticalSectionGate {
    fn default() -> Self {
        Self::new()
    }
}
