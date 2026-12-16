//! Runtime adapters bridging `voice-core` to monotonic clocks and event recording.

use std::time::Instant;

use voice_core::ports::{Clock, EventSink};
use voice_core::{Session, SessionEvent, SessionState, TransitionError};

/// Monotonic clock adapter backed by [`std::time::Instant`].
#[derive(Debug, Clone, Copy)]
pub struct MonotonicClock {
    origin: Instant,
}

impl MonotonicClock {
    /// Creates a monotonic clock anchored at the current instant.
    #[must_use]
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for MonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for MonotonicClock {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

/// Recorded transition emitted by [`EngineRunner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransitionRecord {
    /// State before the transition.
    pub previous: SessionState,
    /// State after the transition.
    pub next: SessionState,
    /// Monotonic timestamp in milliseconds when the transition occurred.
    pub timestamp_ms: u64,
}

/// In-memory [`EventSink`] adapter collecting transition records in arrival order.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VecEventSink {
    events: Vec<TransitionRecord>,
}

impl VecEventSink {
    /// Creates an empty event sink.
    #[must_use]
    pub const fn new() -> Self {
        Self { events: Vec::new() }
    }

    /// Returns all recorded transitions in order.
    #[must_use]
    pub fn events(&self) -> &[TransitionRecord] {
        &self.events
    }
}

impl EventSink for VecEventSink {
    fn on_transition(&mut self, previous: SessionState, next: SessionState, timestamp_ms: u64) {
        self.events.push(TransitionRecord {
            previous,
            next,
            timestamp_ms,
        });
    }
}

/// Runtime coordinator owning a [`Session`], [`MonotonicClock`], and [`VecEventSink`].
#[derive(Debug)]
pub struct EngineRunner {
    session: Session,
    clock: MonotonicClock,
    sink: VecEventSink,
}

impl EngineRunner {
    /// Creates a new runner in [`SessionState::Idle`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            session: Session::new(),
            clock: MonotonicClock::new(),
            sink: VecEventSink::new(),
        }
    }

    /// Applies `event` through the underlying [`Session`] and returns the resulting state.
    ///
    /// # Errors
    ///
    /// Returns [`TransitionError`] if `event` is invalid for the current [`SessionState`].
    pub fn apply(&mut self, event: SessionEvent) -> Result<SessionState, TransitionError> {
        self.session
            .handle_event(event, &self.clock, &mut self.sink)
    }

    /// Returns the current [`SessionState`].
    #[must_use]
    pub const fn state(&self) -> SessionState {
        self.session.state()
    }

    /// Returns the number of turns started so far.
    #[must_use]
    pub const fn turn_count(&self) -> u64 {
        self.session.turn_count()
    }

    /// Returns all transitions recorded by this runner.
    #[must_use]
    pub fn events(&self) -> &[TransitionRecord] {
        self.sink.events()
    }
}

impl Default for EngineRunner {
    fn default() -> Self {
        Self::new()
    }
}

/// Executes a single deterministic smoke turn and returns the final [`SessionState`].
///
/// # Errors
///
/// Propagates any [`TransitionError`] returned by the underlying [`Session`].
pub fn run_smoke_turn() -> Result<SessionState, TransitionError> {
    let mut runner = EngineRunner::new();
    let _: SessionState = runner.apply(SessionEvent::SpeechStarted)?;
    let _: SessionState = runner.apply(SessionEvent::SpeechEnded)?;
    runner.apply(SessionEvent::PlaybackFinished)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_runner_drives_full_turn() {
        let mut runner = EngineRunner::default();
        assert_eq!(
            runner.state(),
            SessionState::Idle,
            "runner should start Idle"
        );

        let listening = runner
            .apply(SessionEvent::SpeechStarted)
            .expect("SpeechStarted should transition to Listening");
        assert_eq!(listening, SessionState::Listening, "expected Listening");
        assert_eq!(runner.turn_count(), 1, "turn count should be 1");

        let speaking = runner
            .apply(SessionEvent::SpeechEnded)
            .expect("SpeechEnded should transition to Speaking");
        assert_eq!(speaking, SessionState::Speaking, "expected Speaking");

        let idle = runner
            .apply(SessionEvent::PlaybackFinished)
            .expect("PlaybackFinished should return to Idle");
        assert_eq!(idle, SessionState::Idle, "expected Idle");
        assert_eq!(runner.events().len(), 3, "three transitions recorded");
        assert_eq!(
            runner.events()[0].previous,
            SessionState::Idle,
            "first transition started from Idle"
        );
    }

    #[test]
    fn smoke_turn_returns_idle() {
        let final_state = run_smoke_turn().expect("smoke turn must succeed");
        assert_eq!(final_state, SessionState::Idle, "smoke turn ends in Idle");
    }
}
