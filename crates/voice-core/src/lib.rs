//! Pure, deterministic voice conversation state machine and synchronous ports.
//!
//! `voice-core` contains zero I/O, zero async runtimes, and zero wall-clock dependencies.

pub mod ports;

use core::fmt;

use ports::{Clock, EventSink};

/// High-level conversational turn-taking state of a voice session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// Waiting for the user to start speaking.
    Idle,
    /// Capturing and transcribing active user speech.
    Listening,
    /// Playing synthesized assistant speech (barge-in remains allowed).
    Speaking,
}

/// Domain events driving transitions in [`Session`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEvent {
    /// Voice activity detected speech onset.
    SpeechStarted,
    /// Endpointer detected end of user speech.
    SpeechEnded,
    /// Audio playback completed without interruption.
    PlaybackFinished,
}

/// Error returned when an event is invalid for the current [`SessionState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransitionError {
    state: SessionState,
    event: SessionEvent,
}

impl TransitionError {
    /// Creates a new transition error for the given `state` and `event`.
    #[must_use]
    pub const fn new(state: SessionState, event: SessionEvent) -> Self {
        Self { state, event }
    }

    /// Returns the state in which the rejected event arrived.
    #[must_use]
    pub const fn state(&self) -> SessionState {
        self.state
    }

    /// Returns the rejected event.
    #[must_use]
    pub const fn event(&self) -> SessionEvent {
        self.event
    }
}

impl fmt::Display for TransitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid event {:?} in state {:?}",
            self.event, self.state
        )
    }
}

impl core::error::Error for TransitionError {}

/// Pure turn-taking state machine tracking active state, timestamp, and turn count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Session {
    state: SessionState,
    last_transition_ms: u64,
    turn_count: u64,
}

impl Session {
    /// Creates a new session in [`SessionState::Idle`] with zero turns recorded.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: SessionState::Idle,
            last_transition_ms: 0,
            turn_count: 0,
        }
    }

    /// Returns the current session state.
    #[must_use]
    pub const fn state(&self) -> SessionState {
        self.state
    }

    /// Returns the timestamp in milliseconds of the most recent accepted transition.
    #[must_use]
    pub const fn last_transition_ms(&self) -> u64 {
        self.last_transition_ms
    }

    /// Returns the number of user speech turns started in this session.
    #[must_use]
    pub const fn turn_count(&self) -> u64 {
        self.turn_count
    }

    /// Applies `event` to the session using `clock` and `sink`, returning the next state.
    ///
    /// # Errors
    ///
    /// Returns [`TransitionError`] when `event` is not valid for the current [`SessionState`].
    ///
    /// # Examples
    ///
    /// ```
    /// use voice_core::{Session, SessionEvent, SessionState};
    /// use voice_core::ports::{Clock, EventSink};
    ///
    /// struct FixedClock(u64);
    /// impl Clock for FixedClock {
    ///     fn now_ms(&self) -> u64 {
    ///         self.0
    ///     }
    /// }
    ///
    /// struct NoopSink;
    /// impl EventSink for NoopSink {
    ///     fn on_transition(&mut self, _prev: SessionState, _next: SessionState, _ms: u64) {}
    /// }
    ///
    /// let mut session = Session::new();
    /// let mut sink = NoopSink;
    /// let next = session.handle_event(SessionEvent::SpeechStarted, &FixedClock(42), &mut sink)?;
    /// assert_eq!(next, SessionState::Listening, "SpeechStarted transitions Idle to Listening");
    /// assert_eq!(session.turn_count(), 1, "starting speech increments turn count");
    /// # Ok::<(), voice_core::TransitionError>(())
    /// ```
    pub fn handle_event<C: Clock, S: EventSink>(
        &mut self,
        event: SessionEvent,
        clock: &C,
        sink: &mut S,
    ) -> Result<SessionState, TransitionError> {
        let next = match (self.state, event) {
            (SessionState::Idle | SessionState::Speaking, SessionEvent::SpeechStarted) => {
                SessionState::Listening
            }
            (SessionState::Listening, SessionEvent::SpeechEnded) => SessionState::Speaking,
            (SessionState::Speaking, SessionEvent::PlaybackFinished) => SessionState::Idle,
            (SessionState::Idle, SessionEvent::SpeechEnded | SessionEvent::PlaybackFinished)
            | (
                SessionState::Listening,
                SessionEvent::SpeechStarted | SessionEvent::PlaybackFinished,
            )
            | (SessionState::Speaking, SessionEvent::SpeechEnded) => {
                return Err(TransitionError::new(self.state, event));
            }
        };

        let previous = self.state;
        let now_ms = clock.now_ms();
        self.state = next;
        self.last_transition_ms = now_ms;
        if next == SessionState::Listening {
            self.turn_count = self.turn_count.saturating_add(1);
        }
        sink.on_transition(previous, next, now_ms);
        Ok(next)
    }
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;

    use super::*;

    struct FakeClock {
        timestamps: [u64; 4],
        index: Cell<usize>,
    }

    impl FakeClock {
        const fn new(timestamps: [u64; 4]) -> Self {
            Self {
                timestamps,
                index: Cell::new(0),
            }
        }
    }

    impl Clock for FakeClock {
        fn now_ms(&self) -> u64 {
            let idx = self.index.get();
            self.index.set(idx.saturating_add(1));
            self.timestamps[idx]
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        records: Vec<(SessionState, SessionState, u64)>,
    }

    impl EventSink for RecordingSink {
        fn on_transition(&mut self, previous: SessionState, next: SessionState, timestamp_ms: u64) {
            self.records.push((previous, next, timestamp_ms));
        }
    }

    #[test]
    fn default_session_starts_idle() {
        let session = Session::default();
        assert_eq!(session, Session::new(), "default must equal Session::new");
        assert_eq!(
            session.state(),
            SessionState::Idle,
            "fresh session starts in Idle"
        );
        assert_eq!(
            session.last_transition_ms(),
            0,
            "fresh session has timestamp 0"
        );
        assert_eq!(session.turn_count(), 0, "fresh session has turn_count 0");
    }

    #[test]
    fn full_turn_and_barge_in_record_transitions() {
        let clock = FakeClock::new([100, 250, 400, 500]);
        let mut sink = RecordingSink::default();
        let mut session = Session::new();

        let listening_state = session
            .handle_event(SessionEvent::SpeechStarted, &clock, &mut sink)
            .expect("Idle -> Listening must succeed");
        assert_eq!(
            listening_state,
            SessionState::Listening,
            "expected Listening"
        );
        assert_eq!(session.turn_count(), 1, "first turn count should be 1");
        assert_eq!(
            session.last_transition_ms(),
            100,
            "timestamp should update to 100"
        );

        let speaking_state = session
            .handle_event(SessionEvent::SpeechEnded, &clock, &mut sink)
            .expect("Listening -> Speaking must succeed");
        assert_eq!(speaking_state, SessionState::Speaking, "expected Speaking");
        assert_eq!(session.turn_count(), 1, "turn count stays 1 on SpeechEnded");
        assert_eq!(
            session.last_transition_ms(),
            250,
            "timestamp should update to 250"
        );

        let idle_state = session
            .handle_event(SessionEvent::PlaybackFinished, &clock, &mut sink)
            .expect("Speaking -> Idle must succeed");
        assert_eq!(idle_state, SessionState::Idle, "expected Idle");
        assert_eq!(
            session.last_transition_ms(),
            400,
            "timestamp should update to 400"
        );

        // Start a second turn and interrupt playback via barge-in.
        let barge_clock = FakeClock::new([450, 475, 500, 0]);
        let _: SessionState = session
            .handle_event(SessionEvent::SpeechStarted, &barge_clock, &mut sink)
            .expect("Idle -> Listening must succeed");
        let _: SessionState = session
            .handle_event(SessionEvent::SpeechEnded, &barge_clock, &mut sink)
            .expect("Listening -> Speaking must succeed");
        let barge_state = session
            .handle_event(SessionEvent::SpeechStarted, &barge_clock, &mut sink)
            .expect("Speaking -> Listening barge-in must succeed");
        assert_eq!(
            barge_state,
            SessionState::Listening,
            "barge-in transitions Speaking to Listening"
        );
        assert_eq!(session.state(), SessionState::Listening, "state updated");
        assert_eq!(session.turn_count(), 3, "barge-in increments turn count");
        assert_eq!(
            session.last_transition_ms(),
            500,
            "timestamp updated on barge-in"
        );

        assert_eq!(
            sink.records,
            vec![
                (SessionState::Idle, SessionState::Listening, 100),
                (SessionState::Listening, SessionState::Speaking, 250),
                (SessionState::Speaking, SessionState::Idle, 400),
                (SessionState::Idle, SessionState::Listening, 450),
                (SessionState::Listening, SessionState::Speaking, 475),
                (SessionState::Speaking, SessionState::Listening, 500),
            ],
            "all accepted transitions must be recorded in order"
        );
    }

    #[test]
    fn invalid_transitions_return_error_without_mutating_state() {
        let clock = FakeClock::new([10, 20, 30, 40]);
        let mut sink = RecordingSink::default();

        // Idle rejects SpeechEnded and PlaybackFinished.
        let mut idle = Session::new();
        for event in [SessionEvent::SpeechEnded, SessionEvent::PlaybackFinished] {
            let err = idle
                .handle_event(event, &clock, &mut sink)
                .expect_err("invalid Idle event must fail");
            assert_eq!(err.state(), SessionState::Idle, "error captures state");
            assert_eq!(err.event(), event, "error captures event");
            assert_eq!(
                err.to_string(),
                format!("invalid event {event:?} in state Idle"),
                "Display format must match"
            );
            assert_eq!(idle, Session::new(), "session must remain unchanged");
        }

        // Listening rejects SpeechStarted and PlaybackFinished.
        let mut listening = Session::new();
        let _: SessionState = listening
            .handle_event(SessionEvent::SpeechStarted, &clock, &mut sink)
            .expect("Idle -> Listening must succeed");
        let listening_snapshot = listening;
        for event in [SessionEvent::SpeechStarted, SessionEvent::PlaybackFinished] {
            let err = listening
                .handle_event(event, &clock, &mut sink)
                .expect_err("invalid Listening event must fail");
            assert_eq!(
                err.state(),
                SessionState::Listening,
                "error captures Listening"
            );
            assert_eq!(err.event(), event, "error captures event");
            assert_eq!(
                listening, listening_snapshot,
                "Listening session remains unchanged"
            );
        }

        // Speaking rejects SpeechEnded.
        let mut speaking = listening;
        let _: SessionState = speaking
            .handle_event(SessionEvent::SpeechEnded, &clock, &mut sink)
            .expect("Listening -> Speaking must succeed");
        let speaking_snapshot = speaking;
        let err = speaking
            .handle_event(SessionEvent::SpeechEnded, &clock, &mut sink)
            .expect_err("Speaking rejects SpeechEnded");
        assert_eq!(
            err,
            TransitionError::new(SessionState::Speaking, SessionEvent::SpeechEnded),
            "TransitionError equality works"
        );
        assert_eq!(
            speaking, speaking_snapshot,
            "Speaking session remains unchanged"
        );

        assert_eq!(
            sink.records,
            vec![
                (SessionState::Idle, SessionState::Listening, 10),
                (SessionState::Listening, SessionState::Speaking, 20),
            ],
            "rejected events must not emit transitions"
        );
    }
}
