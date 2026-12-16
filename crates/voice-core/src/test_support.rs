//! Shared in-memory fakes for `voice-core` unit tests.

use core::cell::RefCell;
use std::collections::VecDeque;

use crate::ports::{
    AudioChunk, CancelCheck, Clock, DuplexAudio, EventSink, LlmClient, PortError, TranscriberPort,
    TtsEngine, VadFrames, VadInfo, VadPort,
};
use crate::{ChatMessage, ResponderEvent, SessionState, TurnId};

/// Scripted monotonic clock returning pre-configured timestamps in FIFO order.
#[derive(Debug)]
pub(crate) struct FakeClock {
    timestamps: RefCell<VecDeque<u64>>,
}

impl FakeClock {
    pub(crate) fn scripted(timestamps: impl IntoIterator<Item = u64>) -> Self {
        Self {
            timestamps: RefCell::new(timestamps.into_iter().collect()),
        }
    }

    pub(crate) fn assert_exhausted(&self) {
        let remaining = self.timestamps.borrow();
        assert!(
            remaining.is_empty(),
            "FakeClock still has unconsumed timestamps: {remaining:?}"
        );
    }
}

impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        self.timestamps
            .borrow_mut()
            .pop_front()
            .expect("FakeClock ran out of scripted timestamps")
    }
}

/// Recording [`EventSink`] capturing all accepted state transitions in order.
#[derive(Debug, Default)]
pub(crate) struct RecordingSink {
    pub(crate) records: Vec<(SessionState, SessionState, u64)>,
}

impl EventSink for RecordingSink {
    fn on_transition(&mut self, previous: SessionState, next: SessionState, timestamp_ms: u64) {
        self.records.push((previous, next, timestamp_ms));
    }
}

/// In-memory [`CancelCheck`] fake matching either no turn or one specific cancelled [`TurnId`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct FakeCancelCheck {
    cancelled_turn: Option<TurnId>,
}

impl FakeCancelCheck {
    pub(crate) const fn active() -> Self {
        Self {
            cancelled_turn: None,
        }
    }

    pub(crate) const fn only(turn_id: TurnId) -> Self {
        Self {
            cancelled_turn: Some(turn_id),
        }
    }
}

impl CancelCheck for FakeCancelCheck {
    fn is_cancelled(&self, turn_id: TurnId) -> bool {
        self.cancelled_turn == Some(turn_id)
    }
}

/// In-memory [`DuplexAudio`] fake recording playback chunks and flushes.
#[derive(Debug)]
pub(crate) struct FakeDuplexAudio {
    capture_rate_hz: u32,
    playback_rate_hz: u32,
    capture_queue: VecDeque<AudioChunk>,
    played: Vec<AudioChunk>,
    flushed_turns: Vec<TurnId>,
}

impl FakeDuplexAudio {
    pub(crate) const fn new(capture_rate_hz: u32, playback_rate_hz: u32) -> Self {
        Self {
            capture_rate_hz,
            playback_rate_hz,
            capture_queue: VecDeque::new(),
            played: Vec::new(),
            flushed_turns: Vec::new(),
        }
    }

    pub(crate) fn push_capture(&mut self, chunk: AudioChunk) {
        self.capture_queue.push_back(chunk);
    }

    pub(crate) fn played(&self) -> &[AudioChunk] {
        &self.played
    }

    pub(crate) fn flushed_turns(&self) -> &[TurnId] {
        &self.flushed_turns
    }
}

impl DuplexAudio for FakeDuplexAudio {
    fn capture_sample_rate_hz(&self) -> u32 {
        self.capture_rate_hz
    }

    fn playback_sample_rate_hz(&self) -> u32 {
        self.playback_rate_hz
    }

    fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError> {
        Ok(self.capture_queue.pop_front())
    }

    fn write_playback(&mut self, _turn_id: TurnId, chunk: &AudioChunk) -> Result<(), PortError> {
        self.played.push(chunk.clone());
        Ok(())
    }

    fn flush_playback(&mut self, turn_id: TurnId) -> Result<(), PortError> {
        self.played.clear();
        self.flushed_turns.push(turn_id);
        Ok(())
    }
}

/// In-memory [`VadPort`] fake returning queued probabilities.
#[derive(Debug)]
pub(crate) struct FakeVadPort {
    info: VadInfo,
    probs: VecDeque<f32>,
    next_frame: u64,
    flushed: bool,
    reset_called: bool,
}

impl FakeVadPort {
    pub(crate) const fn new(sample_rate: u32, frame_samples: usize) -> Self {
        Self {
            info: VadInfo {
                sample_rate,
                frame_samples,
            },
            probs: VecDeque::new(),
            next_frame: 0,
            flushed: false,
            reset_called: false,
        }
    }

    pub(crate) fn enqueue_probs(&mut self, probs: impl IntoIterator<Item = f32>) {
        self.probs.extend(probs);
    }

    pub(crate) const fn was_flushed(&self) -> bool {
        self.flushed
    }

    pub(crate) const fn was_reset(&self) -> bool {
        self.reset_called
    }
}

impl VadPort for FakeVadPort {
    fn info(&self) -> VadInfo {
        self.info
    }

    fn feed(&mut self, _samples: &[f32]) -> Result<VadFrames, PortError> {
        let first_frame = self.next_frame;
        let drained: Vec<f32> = self.probs.drain(..).collect();
        let count = u64::try_from(drained.len()).unwrap_or(u64::MAX);
        self.next_frame = self.next_frame.saturating_add(count);
        Ok(VadFrames {
            probs: drained,
            first_frame,
        })
    }

    fn flush(&mut self) {
        self.flushed = true;
    }

    fn reset(&mut self) {
        self.reset_called = true;
        self.next_frame = 0;
    }
}

/// In-memory [`TranscriberPort`] fake returning a fixed transcript.
#[derive(Debug, Clone)]
pub(crate) struct FakeTranscriberPort {
    transcript: String,
}

impl FakeTranscriberPort {
    pub(crate) fn with_transcript(transcript: impl Into<String>) -> Self {
        Self {
            transcript: transcript.into(),
        }
    }
}

impl TranscriberPort for FakeTranscriberPort {
    fn transcribe(
        &mut self,
        _turn_id: TurnId,
        _pcm: &[f32],
        _sample_rate_hz: u32,
    ) -> Result<String, PortError> {
        Ok(self.transcript.clone())
    }
}

/// In-memory [`LlmClient`] fake replaying scripted [`ResponderEvent`] items.
#[derive(Debug, Clone)]
pub(crate) struct FakeLlmClient {
    events: Vec<ResponderEvent>,
}

impl FakeLlmClient {
    pub(crate) const fn new(events: Vec<ResponderEvent>) -> Self {
        Self { events }
    }
}

impl LlmClient for FakeLlmClient {
    fn stream_response(
        &mut self,
        turn_id: TurnId,
        _messages: &[ChatMessage],
        cancel: &dyn CancelCheck,
        on_event: &mut dyn FnMut(ResponderEvent),
    ) -> Result<(), PortError> {
        for event in &self.events {
            if cancel.is_cancelled(turn_id) {
                return Err(PortError::Cancelled);
            }
            on_event(event.clone());
        }
        Ok(())
    }
}

/// In-memory [`TtsEngine`] fake emitting scripted [`AudioChunk`] slices.
#[derive(Debug, Clone)]
pub(crate) struct FakeTtsEngine {
    chunks: Vec<AudioChunk>,
}

impl FakeTtsEngine {
    pub(crate) const fn new(chunks: Vec<AudioChunk>) -> Self {
        Self { chunks }
    }
}

impl TtsEngine for FakeTtsEngine {
    fn synthesize_clause(
        &mut self,
        turn_id: TurnId,
        _clause_text: &str,
        cancel: &dyn CancelCheck,
        on_chunk: &mut dyn FnMut(AudioChunk),
    ) -> Result<(), PortError> {
        for chunk in &self.chunks {
            if cancel.is_cancelled(turn_id) {
                return Err(PortError::Cancelled);
            }
            on_chunk(chunk.clone());
        }
        Ok(())
    }
}
