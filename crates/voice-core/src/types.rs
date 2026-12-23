//! Domain types, events, actions, conversation history, and latency timings for `voice-core`.

use core::fmt;

/// Monotonically increasing turn identifier used to fence and cancel stale worker outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TurnId(u64);

impl TurnId {
    /// Creates a [`TurnId`] from a raw `u64`.
    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the underlying numeric turn identifier.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Returns the next monotonic [`TurnId`], or `None` on `u64::MAX` overflow.
    #[must_use]
    pub const fn checked_next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(next) => Some(Self(next)),
            None => None,
        }
    }
}

impl fmt::Display for TurnId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// High-level conversational turn-taking state of a [`crate::Session`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// Waiting for user speech onset.
    Idle,
    /// Capturing active user speech until silence hysteresis confirms end-of-turn.
    UserSpeaking,
    /// Transcribing user speech and streaming initial assistant clauses for `turn_id`.
    Thinking {
        /// Active turn identifier.
        turn_id: TurnId,
    },
    /// Synthesizing or playing assistant speech for `turn_id` (barge-in stays active).
    Speaking {
        /// Active turn identifier.
        turn_id: TurnId,
    },
    /// Waiting for background tool or frontier work before speaking a follow-up segment.
    WaitingOnBackground {
        /// Active turn identifier.
        turn_id: TurnId,
    },
}

impl SessionState {
    /// Returns the active [`TurnId`] when the session is in `Thinking`, `Speaking`, or `WaitingOnBackground`.
    #[must_use]
    pub const fn active_turn_id(self) -> Option<TurnId> {
        match self {
            Self::Idle | Self::UserSpeaking => None,
            Self::Thinking { turn_id }
            | Self::Speaking { turn_id }
            | Self::WaitingOnBackground { turn_id } => Some(turn_id),
        }
    }
}

/// Reason an active turn concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOutcome {
    /// Assistant response and audio playback finished cleanly.
    Completed,
    /// User barged in and preempted the active turn.
    Interrupted,
    /// Runtime adapter reported an unrecoverable turn failure.
    Failed,
    /// ASR produced an empty or whitespace-only transcript.
    EmptyTranscript,
}

/// Typed streaming events emitted by an LLM or responder backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResponderEvent {
    /// Incremental assistant text chunk.
    TextDelta(String),
    /// Request to execute an external tool call (Phase 3 seam).
    ToolCall {
        /// Tool call identifier.
        id: String,
        /// Tool name.
        name: String,
        /// JSON-encoded tool arguments.
        arguments_json: String,
    },
    /// Current spoken segment has finished streaming, while background work remains pending.
    SegmentDone,
    /// Entire assistant response for the turn has completed.
    TurnComplete,
}

/// External inputs driving [`crate::Session::handle_event`].
#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    /// Speak supplied text without adding a conversation exchange.
    SayText {
        /// Text to speak.
        text: String,
    },
    /// Start a response to a user turn supplied as text.
    SubmitUserText {
        /// Text of the user turn.
        text: String,
    },
    /// One mono capture frame with its VAD speech probability.
    VadFrame {
        /// Capture PCM samples for this frame.
        samples: Vec<f32>,
        /// Speech probability emitted by VAD in `[0.0, 1.0]`.
        speech_prob: f32,
    },
    /// Final ASR transcript for `turn_id`.
    TranscriptReady {
        /// Turn identifier associated with this transcript.
        turn_id: TurnId,
        /// Transcribed user text.
        text: String,
    },
    /// Responder output event for `turn_id`.
    Responder {
        /// Turn identifier associated with this responder output.
        turn_id: TurnId,
        /// Typed responder payload.
        event: ResponderEvent,
    },
    /// TTS synthesized the first audio chunk for `turn_id`.
    TtsFirstAudio {
        /// Turn identifier associated with this synthesis output.
        turn_id: TurnId,
    },
    /// Output DAC rendered the first spoken sample for `turn_id`.
    DacFirstSample {
        /// Turn identifier associated with this playback event.
        turn_id: TurnId,
    },
    /// Output ring buffer finished playing all queued audio for `turn_id`.
    PlaybackDrained {
        /// Turn identifier associated with the drained playback.
        turn_id: TurnId,
    },
    /// Worker pipeline failed to complete `turn_id`.
    TurnFailed {
        /// Turn identifier that failed.
        turn_id: TurnId,
        /// Human-readable diagnostic reason.
        reason: String,
    },
}

/// Commands emitted synchronously by [`crate::Session::handle_event`] for runtime execution.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionAction {
    /// Run ASR on the committed user utterance audio.
    TranscribeUtterance {
        /// Turn identifier assigned to this utterance.
        turn_id: TurnId,
        /// Mono PCM samples (pre-roll plus speech plus trailing hysteresis), led by the audio of
        /// the turn this one continues when the speaker carried on before its reply.
        pcm: Vec<f32>,
        /// Sample rate of `pcm` in hertz.
        sample_rate_hz: u32,
    },
    /// Prompt the responder with conversation history ending in the user's message.
    StartResponse {
        /// Turn identifier for this response stream.
        turn_id: TurnId,
        /// Bounded history followed by the newly transcribed user message.
        messages: Vec<ChatMessage>,
    },
    /// Synthesize and play a single spoken clause for `turn_id`.
    SpeakClause {
        /// Turn identifier for this clause.
        turn_id: TurnId,
        /// Trimmed clause text to synthesize.
        text: String,
        /// `true` when this clause begins a new sentence (see [`crate::Clause::starts_sentence`]).
        starts_sentence: bool,
    },
    /// Dispatch a tool invocation requested by the responder.
    InvokeTool {
        /// Active turn identifier.
        turn_id: TurnId,
        /// Tool call identifier.
        id: String,
        /// Tool name.
        name: String,
        /// JSON-encoded tool arguments.
        arguments_json: String,
    },
    /// Abort any in-flight ASR, LLM, TTS, or background work for `turn_id`.
    CancelTurn {
        /// Cancelled turn identifier.
        turn_id: TurnId,
    },
    /// Smoothly duck or restore speaker playback gain during potential barge-in in `Speaking`.
    SetPlaybackDucking {
        /// Active turn identifier being ducked or restored.
        turn_id: TurnId,
        /// `true` to duck playback gain; `false` to restore full gain.
        ducked: bool,
    },
    /// Yield-fade and flush queued playback audio for `turn_id`.
    FlushPlayback {
        /// Turn identifier whose playback must be flushed.
        turn_id: TurnId,
    },
    /// Reports final outcome and recorded timings when a turn concludes.
    TurnFinished {
        /// Concluded turn identifier.
        turn_id: TurnId,
        /// Reason the turn ended.
        outcome: TurnOutcome,
        /// Captured per-stage millisecond timestamps for this turn.
        timings: TurnTimings,
    },
}

/// Speaker role in a [`ChatMessage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatRole {
    /// Spoken user utterance.
    User,
    /// Assistant response.
    Assistant,
}

/// Single message entry stored in [`ConversationHistory`] or passed to [`crate::ports::LlmClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    /// Message author role.
    pub role: ChatRole,
    /// Message text content.
    pub content: String,
}

impl ChatMessage {
    /// Creates a [`ChatRole::User`] message.
    #[must_use]
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::User,
            content: content.into(),
        }
    }

    /// Creates a [`ChatRole::Assistant`] message.
    #[must_use]
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
        }
    }
}

/// Bounded sliding window of complete `(User, Assistant)` conversational exchanges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationHistory {
    max_turns: usize,
    messages: Vec<ChatMessage>,
}

impl ConversationHistory {
    /// Creates an empty history retaining at most `max_turns` complete exchanges.
    #[must_use]
    pub const fn new(max_turns: usize) -> Self {
        Self {
            max_turns,
            messages: Vec::new(),
        }
    }

    /// Returns the configured maximum number of retained complete exchanges.
    #[must_use]
    pub const fn max_turns(&self) -> usize {
        self.max_turns
    }

    /// Returns the number of complete exchanges currently stored.
    #[must_use]
    pub fn turn_count(&self) -> usize {
        self.messages.len() / 2
    }

    /// Returns `true` when no exchanges are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Returns all stored messages in alternating `[User, Assistant, ...]` order.
    #[must_use]
    pub fn messages(&self) -> &[ChatMessage] {
        &self.messages
    }

    /// Appends a completed `(user, assistant)` exchange, evicting the oldest pair when at capacity.
    pub fn push_exchange(&mut self, user: impl Into<String>, assistant: impl Into<String>) {
        if self.max_turns == 0 {
            return;
        }
        while self.turn_count() >= self.max_turns {
            drop(self.messages.drain(..2));
        }
        self.messages.push(ChatMessage::user(user));
        self.messages.push(ChatMessage::assistant(assistant));
    }

    /// Returns a cloned message list ending with `user` appended as a pending [`ChatRole::User`] message.
    #[must_use]
    pub fn messages_with_pending_user(&self, user: impl Into<String>) -> Vec<ChatMessage> {
        let mut out = self.messages.clone();
        out.push(ChatMessage::user(user));
        out
    }

    /// Removes all stored exchanges.
    pub fn clear(&mut self) {
        self.messages.clear();
    }
}

/// Monotonic millisecond timestamps and derived stage latencies for a single turn.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TurnTimings {
    /// Timestamp of the first voiced frame in the turn's speech onset (or barge-in onset). For a
    /// turn that continues one cut off before its reply, this is the first piece's onset.
    pub speech_start_ms: Option<u64>,
    /// Timestamp when silence hysteresis committed the user utterance.
    pub vad_end_ms: Option<u64>,
    /// Timestamp when ASR delivered the user transcript.
    pub stt_done_ms: Option<u64>,
    /// Timestamp when the responder emitted its first text delta.
    pub llm_ttft_ms: Option<u64>,
    /// Timestamp when the first spoken clause was emitted for TTS.
    pub first_clause_ms: Option<u64>,
    /// Timestamp when TTS emitted its first synthesized audio chunk.
    pub tts_ttfa_ms: Option<u64>,
    /// Timestamp when the DAC rendered the first spoken audio sample.
    pub dac_first_sample_ms: Option<u64>,
    /// Elapsed milliseconds from first barge-in voiced frame to barge-in confirmation.
    pub barge_in_cutoff_ms: Option<u64>,
}

const fn checked_delta(start: Option<u64>, end: Option<u64>) -> Option<u64> {
    match (start, end) {
        (Some(s), Some(e)) => e.checked_sub(s),
        _ => None,
    }
}

impl TurnTimings {
    /// Elapsed milliseconds from `vad_end_ms` to `dac_first_sample_ms`.
    #[must_use]
    pub const fn mouth_to_ear_ms(&self) -> Option<u64> {
        checked_delta(self.vad_end_ms, self.dac_first_sample_ms)
    }

    /// Elapsed milliseconds from `vad_end_ms` to `stt_done_ms`.
    #[must_use]
    pub const fn stt_latency_ms(&self) -> Option<u64> {
        checked_delta(self.vad_end_ms, self.stt_done_ms)
    }

    /// Elapsed milliseconds from `stt_done_ms` to `llm_ttft_ms`.
    #[must_use]
    pub const fn llm_ttft_latency_ms(&self) -> Option<u64> {
        checked_delta(self.stt_done_ms, self.llm_ttft_ms)
    }

    /// Elapsed milliseconds from `stt_done_ms` to `first_clause_ms`.
    #[must_use]
    pub const fn first_clause_latency_ms(&self) -> Option<u64> {
        checked_delta(self.stt_done_ms, self.first_clause_ms)
    }

    /// Elapsed milliseconds from `first_clause_ms` to `tts_ttfa_ms`.
    #[must_use]
    pub const fn tts_ttfa_latency_ms(&self) -> Option<u64> {
        checked_delta(self.first_clause_ms, self.tts_ttfa_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_id_monotonic_and_overflow_safe() {
        assert_eq!(TurnId::new(0).get(), 0, "raw turn id 0 must match");
        let first = TurnId::new(1);
        assert_eq!(first.get(), 1, "raw turn id 1 must match");
        assert_eq!(TurnId::new(2).get(), 2, "raw turn id 2 must match");
        assert_eq!(first.to_string(), "1", "Display prints numeric turn id");
        assert_eq!(
            first.checked_next(),
            Some(TurnId::new(2)),
            "next increments by 1"
        );
        assert_eq!(
            TurnId::new(u64::MAX).checked_next(),
            None,
            "u64::MAX overflows cleanly to None"
        );
    }

    #[test]
    fn session_state_active_turn_id_covers_all_variants() {
        let tid = TurnId::new(7);
        assert_eq!(
            SessionState::Idle.active_turn_id(),
            None,
            "Idle has no active turn"
        );
        assert_eq!(
            SessionState::UserSpeaking.active_turn_id(),
            None,
            "UserSpeaking has no active turn"
        );
        assert_eq!(
            SessionState::Thinking { turn_id: tid }.active_turn_id(),
            Some(tid),
            "Thinking exposes active turn_id"
        );
        assert_eq!(
            SessionState::Speaking { turn_id: tid }.active_turn_id(),
            Some(tid),
            "Speaking exposes active turn_id"
        );
        assert_eq!(
            SessionState::WaitingOnBackground { turn_id: tid }.active_turn_id(),
            Some(tid),
            "WaitingOnBackground exposes active turn_id"
        );
    }

    #[test]
    fn conversation_history_bounds_and_eviction() {
        let mut zero_cap = ConversationHistory::new(0);
        assert_eq!(zero_cap.max_turns(), 0, "max_turns getter");
        assert!(zero_cap.is_empty(), "new history starts empty");
        zero_cap.push_exchange("hello", "hi");
        assert!(zero_cap.is_empty(), "zero-capacity history retains nothing");

        let mut history = ConversationHistory::new(2);
        assert_eq!(
            history.max_turns(),
            2,
            "non-zero history reports configured capacity"
        );
        assert!(history.is_empty(), "non-zero history starts empty");
        // N - 1 exchanges
        history.push_exchange("u1", "a1");
        assert!(
            !history.is_empty(),
            "history is non-empty after storing an exchange"
        );
        assert_eq!(history.turn_count(), 1, "one exchange stored");
        // N exchanges
        history.push_exchange("u2", "a2");
        assert_eq!(history.turn_count(), 2, "two exchanges stored at capacity");
        // N + 1 exchanges -> evicts oldest complete pair
        history.push_exchange("u3", "a3");
        assert_eq!(history.turn_count(), 2, "capacity remains bounded at 2");
        assert_eq!(
            history.messages(),
            &[
                ChatMessage::user("u2"),
                ChatMessage::assistant("a2"),
                ChatMessage::user("u3"),
                ChatMessage::assistant("a3"),
            ],
            "oldest complete pair evicted and role alternation preserved"
        );

        let with_pending = history.messages_with_pending_user("u4");
        assert_eq!(
            with_pending.last(),
            Some(&ChatMessage::user("u4")),
            "pending user message appended last"
        );
        assert_eq!(
            with_pending.len(),
            5,
            "pending message does not mutate stored history"
        );
        assert_eq!(history.turn_count(), 2, "stored turn count unchanged");

        history.clear();
        assert!(history.is_empty(), "clear empties stored messages");
    }

    #[test]
    fn turn_timings_checked_latencies_handle_valid_missing_and_inverted() {
        let empty = TurnTimings::default();
        assert_eq!(
            empty.mouth_to_ear_ms(),
            None,
            "missing timestamps return None"
        );
        assert_eq!(empty.stt_latency_ms(), None, "missing stt returns None");
        assert_eq!(
            empty.llm_ttft_latency_ms(),
            None,
            "missing ttft returns None"
        );
        assert_eq!(
            empty.first_clause_latency_ms(),
            None,
            "missing first_clause returns None"
        );
        assert_eq!(
            empty.tts_ttfa_latency_ms(),
            None,
            "missing tts_ttfa returns None"
        );

        let valid = TurnTimings {
            speech_start_ms: Some(10),
            vad_end_ms: Some(100),
            stt_done_ms: Some(180),
            llm_ttft_ms: Some(260),
            first_clause_ms: Some(310),
            tts_ttfa_ms: Some(400),
            dac_first_sample_ms: Some(450),
            barge_in_cutoff_ms: None,
        };
        assert_eq!(valid.stt_latency_ms(), Some(80), "stt latency = 180 - 100");
        assert_eq!(
            valid.llm_ttft_latency_ms(),
            Some(80),
            "llm ttft latency = 260 - 180"
        );
        assert_eq!(
            valid.first_clause_latency_ms(),
            Some(130),
            "first clause latency = 310 - 180"
        );
        assert_eq!(
            valid.tts_ttfa_latency_ms(),
            Some(90),
            "tts ttfa latency = 400 - 310"
        );
        assert_eq!(
            valid.mouth_to_ear_ms(),
            Some(350),
            "mouth to ear = 450 - 100"
        );

        let equal = TurnTimings {
            vad_end_ms: Some(50),
            dac_first_sample_ms: Some(50),
            ..TurnTimings::default()
        };
        assert_eq!(equal.mouth_to_ear_ms(), Some(0), "equal timestamps yield 0");

        let inverted = TurnTimings {
            vad_end_ms: Some(200),
            stt_done_ms: Some(150),
            llm_ttft_ms: Some(140),
            first_clause_ms: Some(130),
            tts_ttfa_ms: Some(120),
            dac_first_sample_ms: Some(100),
            ..TurnTimings::default()
        };
        assert_eq!(
            inverted.mouth_to_ear_ms(),
            None,
            "inverted mouth_to_ear returns None without panicking"
        );
        assert_eq!(
            inverted.stt_latency_ms(),
            None,
            "inverted stt_latency returns None"
        );
        assert_eq!(
            inverted.llm_ttft_latency_ms(),
            None,
            "inverted llm_ttft returns None"
        );
        assert_eq!(
            inverted.first_clause_latency_ms(),
            None,
            "inverted first_clause returns None"
        );
        assert_eq!(
            inverted.tts_ttfa_latency_ms(),
            None,
            "inverted tts_ttfa returns None"
        );
    }
}
