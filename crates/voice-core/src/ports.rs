//! Synchronous port traits implemented by runtime adapters outside `voice-core`.

use crate::SessionState;

/// Monotonic millisecond clock port for deterministic domain state transitions.
pub trait Clock {
    /// Returns elapsed monotonic milliseconds since session start.
    fn now_ms(&self) -> u64;
}

/// Synchronous observer port notified on every accepted state transition.
pub trait EventSink {
    /// Records a state transition from `previous` to `next` at `timestamp_ms`.
    fn on_transition(&mut self, previous: SessionState, next: SessionState, timestamp_ms: u64);
}
