//! Zero-tokio multi-threaded [`VoiceEngine`] pipeline coordinator.
//!
//! Wires four dedicated `std::thread` workers (`Audio/AEC/VAD + Session` coordinator,
//! `ASR + LLM`, `TTS`, and `Playback` feeder) around [`voice_core::Session`] with lock-free
//! [`ActiveTurnCancel`] turn fencing, non-blocking clause buffering, PCM chunk slicing, and
//! structured [`TurnReport`] telemetry.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use voice_core::ports::{
    AudioChunk, CancelCheck, Clock, DuplexAudio, EventSink, LlmClient, PortError, TranscriberPort,
    TtsEngine, VadPort,
};
use voice_core::{
    ChatMessage, ChatRole, ResponderEvent, Session, SessionAction, SessionConfig, SessionEvent,
    SessionState, TurnId, TurnOutcome,
};

use crate::MonotonicClock;
use crate::align::{IncrementalAligner, NewlyTimedWord, WordAligner};
use crate::audio::{CpalCapture, CpalPlayback, DuplexCapture, DuplexPlayback};
use crate::cancel::ActiveTurnCancel;
use crate::telemetry::{HeardPhrase, HeardWord, TelemetryObserver, TurnReport};
use crate::vocab::PronunciationLexicon;

/// Default pause, in milliseconds, after which a turn ends: nine 32 ms frames.
///
/// [`VoiceEngineConfig::with_end_of_turn_pause_ms`] with this value leaves
/// [`VoiceEngineConfig::default`] unchanged.
pub const DEFAULT_END_OF_TURN_PAUSE_MS: u32 = 288;

const MIN_SLICE_SAMPLES: usize = 160;
const WORKER_POLL_SLICE: Duration = Duration::from_millis(1);

/// Configuration for [`VoiceEngine`] threads, bounded queues, slicing, and turn limits.
#[derive(Debug, Clone, PartialEq)]
pub struct VoiceEngineConfig {
    /// Pure `voice-core` conversational session configuration.
    pub session: SessionConfig,
    /// Bounded queue capacity for clauses sent from coordinator to TTS worker.
    pub tts_queue_capacity: usize,
    /// Bounded queue capacity for sliced PCM chunks sent from TTS worker to Playback feeder.
    pub playback_queue_capacity: usize,
    /// Target duration in milliseconds for slicing outgoing TTS [`AudioChunk`] payloads.
    pub playback_slice_ms: u32,
    /// Backpressure write timeout passed to synchronous/ring playback adapters.
    pub playback_write_timeout: Duration,
    /// Coordinator idle sleep interval when no capture or worker events are ready.
    pub poll_interval: Duration,
    /// Optional limit on concluded turns before the engine exits cleanly (`None` = unlimited).
    pub max_turns: Option<usize>,
    /// Whole-word pronunciation rewrites applied to spoken clauses right before TTS synthesis.
    pub pronunciation_lexicon: PronunciationLexicon,
}

impl Default for VoiceEngineConfig {
    fn default() -> Self {
        Self {
            session: SessionConfig::default(),
            tts_queue_capacity: 8,
            playback_queue_capacity: 16,
            playback_slice_ms: 20,
            playback_write_timeout: Duration::from_millis(500),
            poll_interval: Duration::from_millis(2),
            max_turns: None,
            pronunciation_lexicon: PronunciationLexicon::default(),
        }
    }
}

impl VoiceEngineConfig {
    /// Sets how long a pause must last before it ends the speaker's turn.
    ///
    /// Sets `session.silence_hysteresis_frames` to `pause_ms` rounded up to whole frames of
    /// `session.frame_samples` at `session.sample_rate_hz`, so set those two first if you change
    /// them. The default is [`DEFAULT_END_OF_TURN_PAUSE_MS`]. A pause of 0 gives 0 frames, which
    /// [`Self::validate`] rejects. A longer pause also delays every reply by the same amount.
    #[must_use]
    pub fn with_end_of_turn_pause_ms(mut self, pause_ms: u32) -> Self {
        let samples_x_1000 =
            u64::from(pause_ms).saturating_mul(u64::from(self.session.sample_rate_hz));
        let frame_x_1000 = u64::try_from(self.session.frame_samples)
            .unwrap_or(u64::MAX)
            .saturating_mul(1000);
        // A zero frame length is left for `validate` to report.
        let frames = if frame_x_1000 == 0 {
            0
        } else {
            samples_x_1000.div_ceil(frame_x_1000)
        };
        self.session.silence_hysteresis_frames = usize::try_from(frames).unwrap_or(usize::MAX);
        self
    }

    /// Validates session parameters, bounded queue capacities, slice size, and timeouts.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if any field is invalid.
    pub fn validate(&self) -> Result<(), PortError> {
        self.session
            .validate()
            .map_err(|err| PortError::Failed(err.to_string()))?;
        if self.tts_queue_capacity == 0 {
            return Err(PortError::Failed(
                "VoiceEngineConfig tts_queue_capacity must be positive".to_owned(),
            ));
        }
        if self.playback_queue_capacity == 0 {
            return Err(PortError::Failed(
                "VoiceEngineConfig playback_queue_capacity must be positive".to_owned(),
            ));
        }
        if self.playback_slice_ms == 0 {
            return Err(PortError::Failed(
                "VoiceEngineConfig playback_slice_ms must be positive".to_owned(),
            ));
        }
        if self.playback_write_timeout.is_zero() {
            return Err(PortError::Failed(
                "VoiceEngineConfig playback_write_timeout must be non-zero".to_owned(),
            ));
        }
        if self.poll_interval.is_zero() {
            return Err(PortError::Failed(
                "VoiceEngineConfig poll_interval must be non-zero".to_owned(),
            ));
        }
        if self.max_turns == Some(0) {
            return Err(PortError::Failed(
                "VoiceEngineConfig max_turns must be >= 1 when specified".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Bundle of runtime ports injected into [`VoiceEngine`].
pub struct EnginePorts<V, A, L, T> {
    /// Streaming VAD detector.
    pub vad: V,
    /// Synchronous speech-to-text transcriber.
    pub transcriber: A,
    /// Streaming responder / LLM client.
    pub llm: L,
    /// Streaming TTS synthesizer.
    pub tts: T,
}

impl<V: fmt::Debug, A: fmt::Debug, L: fmt::Debug, T: fmt::Debug> fmt::Debug
    for EnginePorts<V, A, L, T>
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnginePorts")
            .field("vad", &self.vad)
            .field("transcriber", &self.transcriber)
            .field("llm", &self.llm)
            .field("tts", &self.tts)
            .finish()
    }
}

/// Summary returned when [`VoiceEngineHandle::join`] completes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineSummary {
    /// Per-turn latency and outcome reports recorded in chronological order.
    pub reports: Vec<TurnReport>,
    /// Final [`SessionState`] when the coordinator exited.
    pub final_state: SessionState,
    /// Number of concluded turns with [`TurnOutcome::Completed`].
    pub completed_turns: usize,
    /// Number of concluded turns with [`TurnOutcome::Interrupted`].
    pub interrupted_turns: usize,
    /// Number of concluded turns with [`TurnOutcome::Failed`].
    pub failed_turns: usize,
    /// Number of concluded turns with [`TurnOutcome::EmptyTranscript`].
    pub empty_transcript_turns: usize,
}

/// Capture and lock-free flush half consumed by the `VoiceEngine` coordinator thread.
pub trait AudioCaptureHalf: Send + 'static {
    /// Returns the capture sample rate in hertz.
    fn capture_sample_rate_hz(&self) -> u32;

    /// Pops the next available echo-cancelled capture chunk, or `None` if no chunk is ready.
    ///
    /// # Errors
    ///
    /// Returns [`PortError`] if capture fails or the capture stream closed.
    fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError>;

    /// Immediately fades and flushes any queued playback audio for `turn_id`.
    ///
    /// # Errors
    ///
    /// Returns [`PortError`] if flushing fails.
    fn flush_playback(&mut self, turn_id: TurnId) -> Result<(), PortError>;

    /// Smoothly ducks or restores playback gain during potential barge-in.
    fn set_playback_ducked(&mut self, _ducked: bool) {}

    /// Returns the most recent [`TurnId`] rendered at the DAC when observed asynchronously.
    fn last_rendered_turn_id(&self) -> Option<TurnId> {
        None
    }

    /// Returns cumulative samples consumed/drained by an asynchronous playback renderer, if tracked.
    fn consumed_samples(&self) -> Option<u64> {
        None
    }

    /// Returns `true` when an offline/replay capture source has reached deterministic EOF.
    fn is_capture_eof(&self) -> bool {
        false
    }
}

/// Playback feeder half owned exclusively by the `VoiceEngine` playback worker thread.
pub trait AudioPlaybackHalf: Send + 'static {
    /// Returns the playback stream sample rate in hertz.
    fn playback_sample_rate_hz(&self) -> u32;

    /// Number of interleaved channels counted by the playback sample counters.
    fn playback_channels(&self) -> u16 {
        1
    }

    /// Writes one sliced [`AudioChunk`] for `turn_id`, waiting up to `max_wait` on ring backpressure.
    ///
    /// Returns `Ok(true)` when writing synchronously acts as DAC rendering (no separate hardware
    /// output callback tracks `last_rendered_turn_id`), or `Ok(false)` when an asynchronous output
    /// callback reports DAC rendering through [`AudioCaptureHalf::last_rendered_turn_id`].
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Cancelled`] on barge-in, or another [`PortError`] on playback failure.
    fn write_playback_slice(
        &mut self,
        turn_id: TurnId,
        chunk: &AudioChunk,
        max_wait: Duration,
    ) -> Result<bool, PortError>;

    /// Returns cumulative samples enqueued to an asynchronous ring buffer, if tracked.
    fn enqueued_samples(&self) -> Option<u64> {
        None
    }
}

impl AudioCaptureHalf for DuplexCapture {
    fn capture_sample_rate_hz(&self) -> u32 {
        Self::capture_sample_rate_hz(self)
    }

    fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError> {
        Self::read_capture(self)
    }

    fn flush_playback(&mut self, turn_id: TurnId) -> Result<(), PortError> {
        Self::flush_playback(self, turn_id)
    }

    fn set_playback_ducked(&mut self, ducked: bool) {
        Self::set_playback_ducked(self, ducked);
    }

    fn last_rendered_turn_id(&self) -> Option<TurnId> {
        Self::last_rendered_turn_id(self)
    }

    fn consumed_samples(&self) -> Option<u64> {
        Some(Self::consumed_samples(self))
    }
}

impl AudioPlaybackHalf for DuplexPlayback {
    fn playback_channels(&self) -> u16 {
        Self::playback_channels(self)
    }

    fn playback_sample_rate_hz(&self) -> u32 {
        Self::playback_sample_rate_hz(self)
    }

    fn write_playback_slice(
        &mut self,
        turn_id: TurnId,
        chunk: &AudioChunk,
        max_wait: Duration,
    ) -> Result<bool, PortError> {
        Self::write_playback_with_backpressure(self, turn_id, chunk, max_wait)?;
        Ok(false)
    }

    fn enqueued_samples(&self) -> Option<u64> {
        Some(Self::enqueued_samples(self))
    }
}

impl AudioCaptureHalf for CpalCapture {
    fn capture_sample_rate_hz(&self) -> u32 {
        Self::capture_sample_rate_hz(self)
    }

    fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError> {
        Self::read_capture(self)
    }

    fn flush_playback(&mut self, turn_id: TurnId) -> Result<(), PortError> {
        Self::flush_playback(self, turn_id)
    }

    fn set_playback_ducked(&mut self, ducked: bool) {
        Self::set_playback_ducked(self, ducked);
    }

    fn last_rendered_turn_id(&self) -> Option<TurnId> {
        Self::last_rendered_turn_id(self)
    }

    fn consumed_samples(&self) -> Option<u64> {
        Some(Self::consumed_samples(self))
    }
}

impl AudioPlaybackHalf for CpalPlayback {
    fn playback_channels(&self) -> u16 {
        Self::playback_channels(self)
    }

    fn playback_sample_rate_hz(&self) -> u32 {
        Self::playback_sample_rate_hz(self)
    }

    fn write_playback_slice(
        &mut self,
        turn_id: TurnId,
        chunk: &AudioChunk,
        max_wait: Duration,
    ) -> Result<bool, PortError> {
        Self::write_playback_with_backpressure(self, turn_id, chunk, max_wait)?;
        Ok(false)
    }

    fn enqueued_samples(&self) -> Option<u64> {
        Some(Self::enqueued_samples(self))
    }
}

/// Capture half adapter wrapping any generic `D: DuplexAudio + Send + 'static` behind `Arc<Mutex<D>>`.
#[derive(Debug)]
pub struct SharedDuplexCapture<D> {
    inner: Arc<Mutex<D>>,
}

/// Playback half adapter wrapping any generic `D: DuplexAudio + Send + 'static` behind `Arc<Mutex<D>>`.
#[derive(Debug)]
pub struct SharedDuplexPlayback<D> {
    inner: Arc<Mutex<D>>,
}

/// Splits any generic [`DuplexAudio`] port into capture and playback halves for [`VoiceEngine`].
#[must_use]
pub fn split_generic_duplex<D>(audio: D) -> (SharedDuplexCapture<D>, SharedDuplexPlayback<D>)
where
    D: DuplexAudio + Send + 'static,
{
    let inner = Arc::new(Mutex::new(audio));
    (
        SharedDuplexCapture {
            inner: Arc::clone(&inner),
        },
        SharedDuplexPlayback { inner },
    )
}

impl<D: DuplexAudio + Send + 'static> AudioCaptureHalf for SharedDuplexCapture<D> {
    fn capture_sample_rate_hz(&self) -> u32 {
        self.inner
            .lock()
            .map_or(0, |guard| guard.capture_sample_rate_hz())
    }

    fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| PortError::Failed("duplex audio mutex poisoned".to_owned()))?;
        guard.read_capture()
    }

    fn flush_playback(&mut self, turn_id: TurnId) -> Result<(), PortError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| PortError::Failed("duplex audio mutex poisoned".to_owned()))?;
        guard.flush_playback(turn_id)
    }
}

impl<D: DuplexAudio + Send + 'static> AudioPlaybackHalf for SharedDuplexPlayback<D> {
    fn playback_sample_rate_hz(&self) -> u32 {
        self.inner
            .lock()
            .map_or(0, |guard| guard.playback_sample_rate_hz())
    }

    fn write_playback_slice(
        &mut self,
        turn_id: TurnId,
        chunk: &AudioChunk,
        _max_wait: Duration,
    ) -> Result<bool, PortError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| PortError::Failed("duplex audio mutex poisoned".to_owned()))?;
        guard.write_playback(turn_id, chunk)?;
        Ok(true)
    }
}

enum AsrLlmCommand {
    Transcribe {
        turn_id: TurnId,
        pcm: Vec<f32>,
        sample_rate_hz: u32,
    },
    StartResponse {
        turn_id: TurnId,
        messages: Vec<ChatMessage>,
    },
}

enum TtsCommand {
    SpeakClause {
        turn_id: TurnId,
        text: String,
        starts_sentence: bool,
    },
    EndTurnAudio {
        turn_id: TurnId,
        generation: u64,
    },
}

impl TtsCommand {
    const fn turn_id(&self) -> TurnId {
        match self {
            Self::SpeakClause { turn_id, .. } | Self::EndTurnAudio { turn_id, .. } => *turn_id,
        }
    }
}

enum PlaybackCommand {
    WriteChunk {
        turn_id: TurnId,
        chunk: AudioChunk,
        /// Set on a clause's first chunk only.
        phrase: Option<(u64, HeardPhrase)>,
    },
    WordsTimed {
        turn_id: TurnId,
        phrase_id: u64,
        words: Vec<NewlyTimedWord>,
    },
    EndTurnAudio {
        turn_id: TurnId,
        generation: u64,
    },
}

enum CoordMsg {
    TranscriptReady {
        turn_id: TurnId,
        text: String,
    },
    Responder {
        turn_id: TurnId,
        event: ResponderEvent,
    },
    TtsFirstAudio {
        turn_id: TurnId,
    },
    DacFirstSample {
        turn_id: TurnId,
    },
    PhraseQueued(PlaybackPhrase),
    WordsTimed {
        turn_id: TurnId,
        phrase_id: u64,
        words: Vec<NewlyTimedWord>,
    },
    PlaybackEnqueuedAll {
        turn_id: TurnId,
        generation: u64,
        target_enqueued_samples: Option<u64>,
    },
    TurnFailed {
        turn_id: TurnId,
        reason: String,
    },
}

struct ObserverSink<'a, O: TelemetryObserver> {
    observer: &'a mut O,
}

impl<O: TelemetryObserver> EventSink for ObserverSink<'_, O> {
    fn on_transition(&mut self, previous: SessionState, next: SessionState, timestamp_ms: u64) {
        self.observer.on_transition(previous, next, timestamp_ms);
    }
}

/// Handle to a running multi-threaded [`VoiceEngine`] pipeline.
#[derive(Debug)]
pub struct VoiceEngineHandle {
    control_tx: mpsc::Sender<TextCommand>,
    cancel: ActiveTurnCancel,
    shutdown: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    coordinator: Option<JoinHandle<Result<EngineSummary, PortError>>>,
}

impl VoiceEngineHandle {
    /// Speaks the supplied text through the live playback pipeline.
    ///
    /// Returns whether the coordinator accepted the turn.
    ///
    /// # Errors
    ///
    /// Returns `Failed` for blank text or a call from the session’s coordinator thread,
    /// and `Unavailable` if the session has stopped.
    pub fn say(&self, text: impl Into<String>) -> Result<bool, PortError> {
        self.send_text(text.into(), false)
    }

    /// Submits the supplied text as the next user turn.
    ///
    /// Returns whether the coordinator accepted the turn.
    ///
    /// # Errors
    ///
    /// Returns `Failed` for blank text or a call from the session’s coordinator thread,
    /// and `Unavailable` if the session has stopped.
    pub fn submit_text(&self, text: impl Into<String>) -> Result<bool, PortError> {
        self.send_text(text.into(), true)
    }

    fn send_text(&self, text: String, user_turn: bool) -> Result<bool, PortError> {
        let stopped = || PortError::Unavailable("live session stopped".to_owned());
        if self.shutdown.load(Ordering::Acquire) {
            return Err(stopped());
        }
        if self
            .coordinator
            .as_ref()
            .is_some_and(|coordinator| coordinator.thread().id() == thread::current().id())
        {
            return Err(PortError::Failed(
                "cannot submit text from a live session observer callback".to_owned(),
            ));
        }
        if text.trim().is_empty() {
            return Err(PortError::Failed("text must not be blank".to_owned()));
        }
        let (reply, response) = mpsc::channel();
        self.control_tx
            .send(TextCommand {
                text,
                user_turn,
                reply,
            })
            .map_err(|_| stopped())?;
        response.recv().map_err(|_| stopped())?
    }

    /// Returns a lock-free clone of the active-turn cancellation token.
    #[must_use]
    pub fn cancel_token(&self) -> ActiveTurnCancel {
        self.cancel.clone()
    }

    /// Returns a clone of the coordinator shutdown flag for cross-thread stop handles.
    #[must_use]
    pub(crate) fn shutdown_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutdown)
    }

    /// Signals all pipeline threads to stop at their next check without waiting for join.
    pub fn stop(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.cancel.clear();
    }

    /// Returns `true` when the coordinator thread has exited.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// Waits for the coordinator and all worker threads to finish, returning [`EngineSummary`].
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if a thread panicked or the coordinator exited with an error.
    pub fn join(mut self) -> Result<EngineSummary, PortError> {
        self.join_inner()
    }

    /// Requests immediate shutdown, wakes blocked workers, joins all threads, and returns [`EngineSummary`].
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if a thread panicked or the coordinator exited with an error.
    pub fn shutdown_and_join(mut self) -> Result<EngineSummary, PortError> {
        self.stop();
        self.join_inner()
    }

    fn join_inner(&mut self) -> Result<EngineSummary, PortError> {
        let Some(handle) = self.coordinator.take() else {
            return Err(PortError::Failed(
                "VoiceEngineHandle already joined".to_owned(),
            ));
        };
        handle
            .join()
            .map_err(|_| PortError::Failed("VoiceEngine coordinator thread panicked".to_owned()))?
    }
}

impl Drop for VoiceEngineHandle {
    fn drop(&mut self) {
        self.stop();
        if let Some(handle) = self.coordinator.take() {
            drop(handle.join());
        }
    }
}

/// Multi-threaded phase-1 voice engine orchestrator.
#[derive(Debug, Clone, Copy)]
pub struct VoiceEngine;

impl VoiceEngine {
    /// Spawns a [`VoiceEngine`] over split [`AudioCaptureHalf`] and [`AudioPlaybackHalf`] handles.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if configuration or VAD/capture sample rates/frames mismatch.
    pub fn spawn_split<C, P, V, A, L, T, K, O>(
        config: VoiceEngineConfig,
        capture: C,
        playback: P,
        ports: EnginePorts<V, A, L, T>,
        clock: K,
        observer: O,
    ) -> Result<VoiceEngineHandle, PortError>
    where
        C: AudioCaptureHalf,
        P: AudioPlaybackHalf,
        V: VadPort + Send + 'static,
        A: TranscriberPort + Send + 'static,
        L: LlmClient + Send + 'static,
        T: TtsWorkerSource,
        K: Clock + Send + 'static,
        O: TelemetryObserver + 'static,
    {
        config.validate()?;
        let vad_info = ports.vad.info();
        if vad_info.sample_rate != config.session.sample_rate_hz {
            return Err(PortError::Failed(format!(
                "VAD sample rate {} Hz does not match session sample rate {} Hz",
                vad_info.sample_rate, config.session.sample_rate_hz
            )));
        }
        if vad_info.frame_samples != config.session.frame_samples {
            return Err(PortError::Failed(format!(
                "VAD frame_samples {} does not match session frame_samples {}",
                vad_info.frame_samples, config.session.frame_samples
            )));
        }
        let capture_rate = capture.capture_sample_rate_hz();
        if capture_rate != config.session.sample_rate_hz {
            return Err(PortError::Failed(format!(
                "audio capture sample rate {capture_rate} Hz does not match session sample rate {} Hz",
                config.session.sample_rate_hz
            )));
        }
        if playback.playback_sample_rate_hz() == 0 {
            return Err(PortError::Failed(
                "audio playback sample rate must be positive".to_owned(),
            ));
        }

        let session = Session::new(config.session)
            .map_err(|err| PortError::Failed(format!("invalid session config: {err}")))?;
        let cancel = ActiveTurnCancel::new();
        let shutdown = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));

        let (control_tx, control_rx) = mpsc::channel();
        let coord_cancel = cancel.clone();
        let coord_shutdown = Arc::clone(&shutdown);
        let coord_finished = Arc::clone(&finished);

        let coordinator = thread::Builder::new()
            .name("voice-coordinator".to_owned())
            .spawn(move || {
                let result = run_coordinator(CoordinatorInit {
                    config,
                    session,
                    capture,
                    playback,
                    ports,
                    clock,
                    observer,
                    cancel: coord_cancel,
                    shutdown: coord_shutdown,
                    control_rx,
                });
                coord_finished.store(true, Ordering::Release);
                result
            })
            .map_err(|err| {
                PortError::Failed(format!("failed to spawn VoiceEngine coordinator: {err}"))
            })?;

        Ok(VoiceEngineHandle {
            control_tx,
            cancel,
            shutdown,
            finished,
            coordinator: Some(coordinator),
        })
    }

    /// Spawns a [`VoiceEngine`] over any generic [`DuplexAudio`] implementation.
    ///
    /// # Errors
    ///
    /// Propagates validation or thread spawn failures from [`Self::spawn_split`].
    pub fn spawn_duplex<D, V, A, L, T, O>(
        config: VoiceEngineConfig,
        audio: D,
        ports: EnginePorts<V, A, L, T>,
        observer: O,
    ) -> Result<VoiceEngineHandle, PortError>
    where
        D: DuplexAudio + Send + 'static,
        V: VadPort + Send + 'static,
        A: TranscriberPort + Send + 'static,
        L: LlmClient + Send + 'static,
        T: TtsWorkerSource,
        O: TelemetryObserver + 'static,
    {
        let (capture, playback) = split_generic_duplex(audio);
        Self::spawn_split(
            config,
            capture,
            playback,
            ports,
            MonotonicClock::new(),
            observer,
        )
    }

    /// Spawns a [`VoiceEngine`] over a [`crate::DuplexPipeline`] using lock-free split halves.
    ///
    /// # Errors
    ///
    /// Propagates validation or thread spawn failures from [`Self::spawn_split`].
    pub fn spawn_pipeline<V, A, L, T, O>(
        config: VoiceEngineConfig,
        pipeline: crate::DuplexPipeline,
        ports: EnginePorts<V, A, L, T>,
        observer: O,
    ) -> Result<VoiceEngineHandle, PortError>
    where
        V: VadPort + Send + 'static,
        A: TranscriberPort + Send + 'static,
        L: LlmClient + Send + 'static,
        T: TtsWorkerSource,
        O: TelemetryObserver + 'static,
    {
        let (capture, playback) = pipeline.split();
        Self::spawn_split(
            config,
            capture,
            playback,
            ports,
            MonotonicClock::new(),
            observer,
        )
    }

    /// Spawns a [`VoiceEngine`] over a [`crate::CpalDuplexAudio`] instance using lock-free split halves.
    ///
    /// # Errors
    ///
    /// Propagates validation or thread spawn failures from [`Self::spawn_split`].
    pub fn spawn_cpal<V, A, L, T, O>(
        config: VoiceEngineConfig,
        audio: crate::CpalDuplexAudio,
        ports: EnginePorts<V, A, L, T>,
        observer: O,
    ) -> Result<VoiceEngineHandle, PortError>
    where
        V: VadPort + Send + 'static,
        A: TranscriberPort + Send + 'static,
        L: LlmClient + Send + 'static,
        T: TtsWorkerSource,
        O: TelemetryObserver + 'static,
    {
        let (capture, playback) = audio.split();
        Self::spawn_split(
            config,
            capture,
            playback,
            ports,
            MonotonicClock::new(),
            observer,
        )
    }
}

struct TextCommand {
    text: String,
    user_turn: bool,
    reply: mpsc::Sender<Result<bool, PortError>>,
}

struct CoordinatorInit<C, P, V, A, L, T, K, O> {
    control_rx: mpsc::Receiver<TextCommand>,
    config: VoiceEngineConfig,
    session: Session,
    capture: C,
    playback: P,
    ports: EnginePorts<V, A, L, T>,
    clock: K,
    observer: O,
    cancel: ActiveTurnCancel,
    shutdown: Arc<AtomicBool>,
}

struct PlaybackPhrase {
    id: u64,
    heard: HeardPhrase,
    start: Option<u64>,
    samples_per_second: u64,
    reported_end: usize,
    words: VecDeque<(std::ops::Range<usize>, u64)>,
}

impl PlaybackPhrase {
    fn add_words(&mut self, consumed: u64, words: Vec<NewlyTimedWord>) {
        let Some(start) = self.start else {
            return;
        };
        for word in words {
            let offset = word
                .start
                .as_nanos()
                .saturating_mul(u128::from(self.samples_per_second))
                / 1_000_000_000;
            let position = start.saturating_add(u64::try_from(offset).unwrap_or(u64::MAX));
            if position >= consumed && word.range.start >= self.reported_end {
                self.words.push_back((word.range, position));
            }
        }
        self.words
            .make_contiguous()
            .sort_unstable_by_key(|(range, _)| range.start);
    }
}

#[derive(Debug, Clone, Copy)]
struct PendingDrain {
    turn_id: TurnId,
    generation: u64,
    target_enqueued_samples: Option<u64>,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent coordinator flags for DAC telemetry, segment audio dispatch, and capture lifecycle"
)]
struct CoordinatorState<C, V, K, O> {
    config: VoiceEngineConfig,
    session: Session,
    capture: C,
    vad: V,
    clock: K,
    observer: O,
    cancel: ActiveTurnCancel,
    shutdown: Arc<AtomicBool>,
    asr_llm_tx: Option<mpsc::Sender<AsrLlmCommand>>,
    tts_tx: Option<SyncSender<TtsCommand>>,
    coord_rx: Receiver<CoordMsg>,
    outbound_clauses: VecDeque<TtsCommand>,
    capture_fifo: VecDeque<f32>,
    vad_pending_frames: VecDeque<Vec<f32>>,
    active_turn_id: Option<TurnId>,
    active_user_transcript: Option<String>,
    active_assistant_text: String,
    reported_dac_first_sample: bool,
    segment_audio_dispatched: bool,
    audio_generation: u64,
    pending_drain: Option<PendingDrain>,
    /// Phrases queued for playback and not yet heard, in spoken order.
    waiting_phrases: VecDeque<PlaybackPhrase>,
    active_phrase: Option<PlaybackPhrase>,
    reports: Vec<TurnReport>,
    completed_turns: usize,
    interrupted_turns: usize,
    failed_turns: usize,
    empty_transcript_turns: usize,
    saw_capture_chunk: bool,
    capture_closed: bool,
}

impl<C: AudioCaptureHalf, V: VadPort, K: Clock, O: TelemetryObserver> CoordinatorState<C, V, K, O> {
    fn should_stop(&self) -> bool {
        if self.shutdown.load(Ordering::Acquire) {
            return true;
        }
        if let Some(max) = self.config.max_turns
            && self.reports.len() >= max
        {
            return true;
        }
        if self.capture_closed
            && matches!(
                self.session.state(),
                SessionState::Idle | SessionState::UserSpeaking
            )
            && self.outbound_clauses.is_empty()
        {
            return true;
        }
        false
    }

    fn drain_outbound_tts(&mut self) -> bool {
        let Some(tts_tx) = self.tts_tx.as_ref() else {
            self.outbound_clauses.clear();
            return false;
        };
        let mut progressed = false;
        while let Some(cmd) = self.outbound_clauses.pop_front() {
            if self.cancel.is_cancelled(cmd.turn_id()) {
                progressed = true;
                continue;
            }
            match tts_tx.try_send(cmd) {
                Ok(()) => progressed = true,
                Err(TrySendError::Full(cmd)) => {
                    self.outbound_clauses.push_front(cmd);
                    break;
                }
                Err(TrySendError::Disconnected(_)) => {
                    self.outbound_clauses.clear();
                    break;
                }
            }
        }
        progressed
    }

    fn drain_coord_messages(&mut self) -> Result<bool, PortError> {
        let mut progressed = false;
        while let Ok(msg) = self.coord_rx.try_recv() {
            progressed = true;
            self.handle_coord_msg(msg)?;
            if self.should_stop() {
                break;
            }
        }
        Ok(progressed)
    }

    fn handle_coord_msg(&mut self, msg: CoordMsg) -> Result<(), PortError> {
        match msg {
            CoordMsg::TranscriptReady { turn_id, text } => {
                if self.cancel.is_cancelled(turn_id) {
                    return Ok(());
                }
                let actions =
                    self.apply_session_event(SessionEvent::TranscriptReady { turn_id, text });
                self.dispatch_actions(actions)
            }
            CoordMsg::Responder { turn_id, event } => {
                if self.cancel.is_cancelled(turn_id) {
                    return Ok(());
                }
                if let ResponderEvent::TextDelta(ref delta) = event
                    && self.active_turn_id == Some(turn_id)
                {
                    self.active_assistant_text.push_str(delta);
                }
                let end_audio = matches!(
                    event,
                    ResponderEvent::TurnComplete | ResponderEvent::SegmentDone
                );
                let actions = self.apply_session_event(SessionEvent::Responder { turn_id, event });
                self.dispatch_actions(actions)?;
                if end_audio {
                    self.end_turn_audio(turn_id);
                }
                Ok(())
            }
            CoordMsg::TtsFirstAudio { turn_id } => {
                if self.cancel.is_cancelled(turn_id) {
                    return Ok(());
                }
                let actions = self.apply_session_event(SessionEvent::TtsFirstAudio { turn_id });
                self.dispatch_actions(actions)
            }
            CoordMsg::DacFirstSample { turn_id } => {
                if self.cancel.is_cancelled(turn_id) {
                    return Ok(());
                }
                if self.active_turn_id == Some(turn_id) && !self.reported_dac_first_sample {
                    self.reported_dac_first_sample = true;
                    let actions =
                        self.apply_session_event(SessionEvent::DacFirstSample { turn_id });
                    self.dispatch_actions(actions)?;
                }
                Ok(())
            }
            CoordMsg::PhraseQueued(phrase) => {
                let turn_id = phrase.heard.turn_id;
                if !self.cancel.is_cancelled(turn_id)
                    && self.session.state().active_turn_id() == Some(turn_id)
                {
                    self.waiting_phrases.push_back(phrase);
                }
                Ok(())
            }
            CoordMsg::WordsTimed {
                turn_id,
                phrase_id,
                words,
            } => {
                self.add_timed_words(turn_id, phrase_id, words);
                Ok(())
            }
            CoordMsg::PlaybackEnqueuedAll {
                turn_id,
                generation,
                target_enqueued_samples,
            } => {
                if !self.cancel.is_cancelled(turn_id)
                    && self.session.state().active_turn_id() == Some(turn_id)
                    && generation == self.audio_generation
                {
                    self.pending_drain = Some(PendingDrain {
                        turn_id,
                        generation,
                        target_enqueued_samples,
                    });
                }
                Ok(())
            }
            CoordMsg::TurnFailed { turn_id, reason } => {
                if self.cancel.is_cancelled(turn_id) {
                    return Ok(());
                }
                let actions =
                    self.apply_session_event(SessionEvent::TurnFailed { turn_id, reason });
                self.dispatch_actions(actions)
            }
        }
    }

    fn add_timed_words(&mut self, turn_id: TurnId, phrase_id: u64, words: Vec<NewlyTimedWord>) {
        if !self.cancel.is_cancelled(turn_id)
            && self.session.state().active_turn_id() == Some(turn_id)
            && let Some(consumed) = self.capture.consumed_samples()
            && let Some(phrase) = self
                .active_phrase
                .iter_mut()
                .chain(&mut self.waiting_phrases)
                .find(|phrase| phrase.id == phrase_id)
        {
            phrase.add_words(consumed, words);
        }
    }

    /// Reports the waiting phrases whose first sample has been consumed.
    fn report_heard_phrases(&mut self, consumed: Option<u64>) -> bool {
        let mut progressed = false;
        while let Some(phrase) = self.waiting_phrases.front() {
            let turn_id = phrase.heard.turn_id;
            let live = !self.cancel.is_cancelled(turn_id)
                && self.session.state().active_turn_id() == Some(turn_id);
            let heard = phrase
                .start
                .is_none_or(|start| consumed.is_some_and(|count| count > start));
            if live && !heard {
                break;
            }
            if live {
                let _: bool = self.report_active_words(phrase.start.or(consumed));
                self.active_phrase = self.waiting_phrases.pop_front();
                if let Some(active) = &self.active_phrase {
                    self.observer.on_phrase_heard(&active.heard);
                }
            } else {
                drop(self.waiting_phrases.pop_front());
            }
            progressed = true;
        }
        progressed | self.report_active_words(consumed)
    }

    fn report_active_words(&mut self, consumed: Option<u64>) -> bool {
        let (Some(phrase), Some(consumed)) = (&mut self.active_phrase, consumed) else {
            return false;
        };
        let turn_id = phrase.heard.turn_id;
        if self.cancel.is_cancelled(turn_id)
            || self.session.state().active_turn_id() != Some(turn_id)
        {
            return false;
        }
        let mut progressed = false;
        while phrase
            .words
            .front()
            .is_some_and(|(_, start)| consumed > *start)
        {
            if let Some((range, _)) = phrase.words.pop_front() {
                phrase.reported_end = range.end;
                self.observer.on_word_heard(&HeardWord { turn_id, range });
                progressed = true;
            }
        }
        progressed
    }

    fn poll_playback_observations(&mut self) -> Result<bool, PortError> {
        // One reading serves both checks: a drain seen here must not outrun the phrase reports.
        let consumed = self.capture.consumed_samples();
        let mut progressed = self.report_heard_phrases(consumed);
        if let Some(active_tid) = self.session.state().active_turn_id()
            && !self.reported_dac_first_sample
            && self.capture.last_rendered_turn_id() == Some(active_tid)
        {
            self.reported_dac_first_sample = true;
            let actions = self.apply_session_event(SessionEvent::DacFirstSample {
                turn_id: active_tid,
            });
            self.dispatch_actions(actions)?;
            progressed = true;
        }

        if let Some(pending) = self.pending_drain {
            if self.session.state().active_turn_id() != Some(pending.turn_id)
                || self.cancel.is_cancelled(pending.turn_id)
                || pending.generation != self.audio_generation
            {
                self.pending_drain = None;
                return Ok(progressed);
            }
            let is_drained = match pending.target_enqueued_samples {
                None => true,
                Some(target) => consumed.is_some_and(|count| count >= target),
            };
            if is_drained {
                if !self.reported_dac_first_sample
                    && (pending.target_enqueued_samples.is_none()
                        || self.capture.last_rendered_turn_id() == Some(pending.turn_id))
                {
                    self.reported_dac_first_sample = true;
                    let actions = self.apply_session_event(SessionEvent::DacFirstSample {
                        turn_id: pending.turn_id,
                    });
                    self.dispatch_actions(actions)?;
                }
                self.pending_drain = None;
                let actions = self.apply_session_event(SessionEvent::PlaybackDrained {
                    turn_id: pending.turn_id,
                });
                self.dispatch_actions(actions)?;
                progressed = true;
            }
        }

        Ok(progressed)
    }

    fn poll_capture_and_vad(&mut self) -> Result<bool, PortError> {
        let chunk = match self.capture.read_capture() {
            Ok(Some(chunk)) => {
                self.saw_capture_chunk = true;
                chunk
            }
            Ok(None) => {
                if self.capture.is_capture_eof() {
                    self.capture_closed = true;
                }
                return Ok(false);
            }
            Err(PortError::Unavailable(msg)) => {
                if self.saw_capture_chunk
                    || !self.reports.is_empty()
                    || self.capture.is_capture_eof()
                {
                    self.capture_closed = true;
                    return Ok(false);
                }
                return Err(PortError::Unavailable(msg));
            }
            Err(err) => return Err(err),
        };

        if chunk.sample_rate_hz != self.config.session.sample_rate_hz {
            return Err(PortError::Failed(format!(
                "capture chunk sample rate {} Hz does not match expected {} Hz",
                chunk.sample_rate_hz, self.config.session.sample_rate_hz
            )));
        }

        self.capture_fifo.extend(chunk.pcm);
        let frame_samples = self.config.session.frame_samples;
        while self.capture_fifo.len() >= frame_samples {
            let mut frame = Vec::with_capacity(frame_samples);
            for _ in 0..frame_samples {
                if let Some(sample) = self.capture_fifo.pop_front() {
                    frame.push(sample);
                }
            }
            let vad_frames = self.vad.feed(&frame)?;
            self.vad_pending_frames.push_back(frame);
            for prob in vad_frames.probs {
                let samples = self
                    .vad_pending_frames
                    .pop_front()
                    .unwrap_or_else(|| vec![0.0_f32; frame_samples]);
                let actions = self.apply_session_event(SessionEvent::VadFrame {
                    samples,
                    speech_prob: prob,
                });
                self.dispatch_actions(actions)?;
                if self.should_stop() {
                    return Ok(true);
                }
            }
        }

        Ok(true)
    }

    fn apply_session_event(&mut self, event: SessionEvent) -> Vec<SessionAction> {
        let mut sink = ObserverSink {
            observer: &mut self.observer,
        };
        self.session.handle_event(event, &self.clock, &mut sink)
    }

    fn dispatch_actions(&mut self, actions: Vec<SessionAction>) -> Result<(), PortError> {
        for action in actions {
            self.dispatch_action(action)?;
        }
        Ok(())
    }

    fn begin_turn(&mut self, turn_id: TurnId) {
        if self.active_turn_id == Some(turn_id) {
            return;
        }
        self.capture.set_playback_ducked(false);
        self.cancel.set_active(turn_id);
        self.active_turn_id = Some(turn_id);
        self.active_user_transcript = None;
        self.active_assistant_text.clear();
        self.reported_dac_first_sample = false;
        self.segment_audio_dispatched = false;
        self.audio_generation = 0;
        self.pending_drain = None;
        self.waiting_phrases.clear();
        self.active_phrase = None;
    }

    fn dispatch_action(&mut self, action: SessionAction) -> Result<(), PortError> {
        match action {
            SessionAction::TranscribeUtterance {
                turn_id,
                pcm,
                sample_rate_hz,
            } => {
                self.begin_turn(turn_id);
                if let Some(tx) = self.asr_llm_tx.as_ref() {
                    drop(tx.send(AsrLlmCommand::Transcribe {
                        turn_id,
                        pcm,
                        sample_rate_hz,
                    }));
                }
            }
            SessionAction::StartResponse { turn_id, messages } => {
                self.begin_turn(turn_id);
                self.active_user_transcript = messages
                    .iter()
                    .rev()
                    .find(|msg| msg.role == ChatRole::User)
                    .map(|msg| msg.content.clone());
                if let Some(tx) = self.asr_llm_tx.as_ref() {
                    drop(tx.send(AsrLlmCommand::StartResponse { turn_id, messages }));
                }
            }
            SessionAction::SpeakClause {
                turn_id,
                text,
                starts_sentence,
            } => {
                self.begin_turn(turn_id);
                self.segment_audio_dispatched = true;
                self.audio_generation = self.audio_generation.saturating_add(1);
                self.pending_drain = None;
                self.outbound_clauses.push_back(TtsCommand::SpeakClause {
                    turn_id,
                    text,
                    starts_sentence,
                });
                let _: bool = self.drain_outbound_tts();
            }
            SessionAction::InvokeTool { .. } => {
                // Phase 3 MCP/tool-execution seam: unused in Phase 1.
            }
            SessionAction::CancelTurn { turn_id } => {
                if self.cancel.cancel_turn(turn_id) {
                    self.active_turn_id = None;
                }
                self.outbound_clauses.clear();
                self.segment_audio_dispatched = false;
                self.audio_generation = 0;
                self.pending_drain = None;
                self.waiting_phrases.clear();
                self.active_phrase = None;
                self.reported_dac_first_sample = false;
                if self.active_turn_id == Some(turn_id) {
                    self.active_turn_id = None;
                }
            }
            SessionAction::SetPlaybackDucking { turn_id: _, ducked } => {
                self.capture.set_playback_ducked(ducked);
            }
            SessionAction::FlushPlayback { turn_id } => {
                self.capture.flush_playback(turn_id)?;
            }
            SessionAction::TurnFinished {
                turn_id,
                outcome,
                timings,
            } => {
                self.record_finished_turn(turn_id, outcome, timings);
            }
        }
        Ok(())
    }

    fn record_finished_turn(
        &mut self,
        turn_id: TurnId,
        outcome: TurnOutcome,
        timings: voice_core::TurnTimings,
    ) {
        self.capture.set_playback_ducked(false);
        if self.cancel.cancel_turn(turn_id) {
            self.active_turn_id = None;
        }
        self.segment_audio_dispatched = false;
        self.audio_generation = 0;
        self.pending_drain = None;
        self.waiting_phrases.clear();
        self.active_phrase = None;
        self.reported_dac_first_sample = false;
        self.active_turn_id = None;

        match outcome {
            TurnOutcome::Completed => {
                self.completed_turns = self.completed_turns.saturating_add(1);
            }
            TurnOutcome::Interrupted => {
                self.interrupted_turns = self.interrupted_turns.saturating_add(1);
            }
            TurnOutcome::Failed => {
                self.failed_turns = self.failed_turns.saturating_add(1);
            }
            TurnOutcome::EmptyTranscript => {
                self.empty_transcript_turns = self.empty_transcript_turns.saturating_add(1);
            }
        }

        let user_text = self.active_user_transcript.take();
        let assistant_text = if self.active_assistant_text.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.active_assistant_text))
        };
        let report =
            TurnReport::from_turn(turn_id, outcome, timings).with_texts(user_text, assistant_text);
        self.observer.on_turn_report(&report);
        self.reports.push(report);
    }

    fn end_turn_audio(&mut self, turn_id: TurnId) {
        if self.session.state().active_turn_id() == Some(turn_id) && self.segment_audio_dispatched {
            self.segment_audio_dispatched = false;
            self.outbound_clauses.push_back(TtsCommand::EndTurnAudio {
                turn_id,
                generation: self.audio_generation,
            });
            let _: bool = self.drain_outbound_tts();
        }
    }

    fn dispatch_text(&mut self, text: String, user_turn: bool) -> Result<bool, PortError> {
        let (event, exact_text) = if user_turn {
            (SessionEvent::SubmitUserText { text }, None)
        } else {
            (SessionEvent::SayText { text: text.clone() }, Some(text))
        };
        let actions = self.apply_session_event(event);
        if actions.is_empty() {
            return Ok(false);
        }
        self.dispatch_actions(actions)?;
        if let (Some(spoken), Some(turn_id)) = (exact_text, self.session.state().active_turn_id()) {
            self.active_assistant_text = spoken;
            self.end_turn_audio(turn_id);
        }
        Ok(true)
    }

    fn run_loop(&mut self, control_rx: &mpsc::Receiver<TextCommand>) -> Result<(), PortError> {
        while !self.should_stop() {
            let mut progressed = self.drain_coord_messages()?;
            if self.should_stop() {
                break;
            }
            if self.poll_playback_observations()? {
                progressed = true;
            }
            if self.drain_outbound_tts() {
                progressed = true;
            }
            if self.poll_capture_and_vad()? {
                progressed = true;
            }
            if self.should_stop() {
                break;
            }
            if let Ok(command) = control_rx.try_recv() {
                let result = self.dispatch_text(command.text, command.user_turn);
                drop(command.reply.send(result.clone()));
                let _accepted = result?;
                progressed = true;
            }
            if !progressed {
                thread::sleep(self.config.poll_interval);
            }
        }
        Ok(())
    }

    fn into_summary(self) -> EngineSummary {
        EngineSummary {
            reports: self.reports,
            final_state: self.session.state(),
            completed_turns: self.completed_turns,
            interrupted_turns: self.interrupted_turns,
            failed_turns: self.failed_turns,
            empty_transcript_turns: self.empty_transcript_turns,
        }
    }
}

fn run_coordinator<C, P, V, A, L, T, K, O>(
    init: CoordinatorInit<C, P, V, A, L, T, K, O>,
) -> Result<EngineSummary, PortError>
where
    C: AudioCaptureHalf,
    P: AudioPlaybackHalf,
    V: VadPort + Send + 'static,
    A: TranscriberPort + Send + 'static,
    L: LlmClient + Send + 'static,
    T: TtsWorkerSource,
    K: Clock + Send + 'static,
    O: TelemetryObserver + 'static,
{
    let (asr_llm_tx, asr_llm_rx) = mpsc::channel::<AsrLlmCommand>();
    let (tts_tx, tts_rx) = mpsc::sync_channel::<TtsCommand>(init.config.tts_queue_capacity);
    let (playback_tx, playback_rx) =
        mpsc::sync_channel::<PlaybackCommand>(init.config.playback_queue_capacity);
    let (coord_tx, coord_rx) = mpsc::channel::<CoordMsg>();

    let asr_llm_handle = spawn_asr_llm_worker(
        init.ports.transcriber,
        init.ports.llm,
        asr_llm_rx,
        coord_tx.clone(),
        init.cancel.clone(),
        Arc::clone(&init.shutdown),
    )?;
    let tts_handle = init.ports.tts.start(TtsWorkerInit {
        playback_slice_ms: init.config.playback_slice_ms,
        pronunciation_lexicon: init.config.pronunciation_lexicon.clone(),
        rx: tts_rx,
        playback_tx,
        coord_tx: coord_tx.clone(),
        cancel: init.cancel.clone(),
        shutdown: Arc::clone(&init.shutdown),
    })?;
    let playback_handle = spawn_playback_worker(
        init.playback,
        init.config.playback_slice_ms,
        init.config.playback_write_timeout,
        playback_rx,
        coord_tx,
        init.cancel.clone(),
        Arc::clone(&init.shutdown),
    )?;

    let mut state = CoordinatorState {
        config: init.config,
        session: init.session,
        capture: init.capture,
        vad: init.ports.vad,
        clock: init.clock,
        observer: init.observer,
        cancel: init.cancel,
        shutdown: init.shutdown,
        asr_llm_tx: Some(asr_llm_tx),
        tts_tx: Some(tts_tx),
        coord_rx,
        outbound_clauses: VecDeque::new(),
        capture_fifo: VecDeque::new(),
        vad_pending_frames: VecDeque::new(),
        active_turn_id: None,
        active_user_transcript: None,
        active_assistant_text: String::new(),
        reported_dac_first_sample: false,
        segment_audio_dispatched: false,
        audio_generation: 0,
        pending_drain: None,
        waiting_phrases: VecDeque::new(),
        active_phrase: None,
        reports: Vec::new(),
        completed_turns: 0,
        interrupted_turns: 0,
        failed_turns: 0,
        empty_transcript_turns: 0,
        saw_capture_chunk: false,
        capture_closed: false,
    };

    let loop_result = state.run_loop(&init.control_rx);
    drop(init.control_rx);

    state.shutdown.store(true, Ordering::Release);
    if let Some(active_tid) = state.session.state().active_turn_id() {
        drop(state.capture.flush_playback(active_tid));
    }
    state.capture.set_playback_ducked(false);
    state.cancel.clear();
    state.outbound_clauses.clear();
    drop(state.asr_llm_tx.take());
    drop(state.tts_tx.take());

    let join_asr = asr_llm_handle.join();
    let join_tts = tts_handle.join();
    let join_playback = playback_handle.join();

    loop_result?;
    if join_asr.is_err() || join_tts.is_err() || join_playback.is_err() {
        return Err(PortError::Failed(
            "a VoiceEngine worker thread panicked".to_owned(),
        ));
    }

    Ok(state.into_summary())
}

fn spawn_asr_llm_worker<A, L>(
    mut transcriber: A,
    mut llm: L,
    rx: Receiver<AsrLlmCommand>,
    coord_tx: mpsc::Sender<CoordMsg>,
    cancel: ActiveTurnCancel,
    shutdown: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, PortError>
where
    A: TranscriberPort + Send + 'static,
    L: LlmClient + Send + 'static,
{
    thread::Builder::new()
        .name("voice-asr-llm".to_owned())
        .spawn(move || {
            while let Ok(cmd) = rx.recv() {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                match cmd {
                    AsrLlmCommand::Transcribe {
                        turn_id,
                        pcm,
                        sample_rate_hz,
                    } => {
                        if cancel.is_cancelled(turn_id) {
                            continue;
                        }
                        match transcriber.transcribe(turn_id, &pcm, sample_rate_hz) {
                            Ok(text) => {
                                if !cancel.is_cancelled(turn_id) {
                                    drop(
                                        coord_tx.send(CoordMsg::TranscriptReady { turn_id, text }),
                                    );
                                }
                            }
                            Err(PortError::Cancelled) => {}
                            Err(err) => {
                                if !cancel.is_cancelled(turn_id) {
                                    drop(coord_tx.send(CoordMsg::TurnFailed {
                                        turn_id,
                                        reason: err.to_string(),
                                    }));
                                }
                            }
                        }
                    }
                    AsrLlmCommand::StartResponse { turn_id, messages } => {
                        if cancel.is_cancelled(turn_id) {
                            continue;
                        }
                        let mut on_event = |event: ResponderEvent| {
                            if !cancel.is_cancelled(turn_id) {
                                drop(coord_tx.send(CoordMsg::Responder { turn_id, event }));
                            }
                        };
                        match llm.stream_response(turn_id, &messages, &cancel, &mut on_event) {
                            Ok(()) | Err(PortError::Cancelled) => {}
                            Err(err) => {
                                if !cancel.is_cancelled(turn_id) {
                                    drop(coord_tx.send(CoordMsg::TurnFailed {
                                        turn_id,
                                        reason: err.to_string(),
                                    }));
                                }
                            }
                        }
                    }
                }
            }
        })
        .map_err(|err| PortError::Failed(format!("failed to spawn ASR/LLM worker thread: {err}")))
}

fn slice_samples_for_rate(sample_rate_hz: u32, slice_ms: u32) -> usize {
    let computed = u64::from(sample_rate_hz)
        .saturating_mul(u64::from(slice_ms))
        .saturating_div(1_000);
    usize::try_from(computed)
        .unwrap_or(usize::MAX)
        .max(MIN_SLICE_SAMPLES)
}

fn send_playback_cancellable(
    tx: &SyncSender<PlaybackCommand>,
    cmd: PlaybackCommand,
    turn_id: TurnId,
    cancel: &ActiveTurnCancel,
    shutdown: &AtomicBool,
) -> bool {
    let mut pending = cmd;
    loop {
        if shutdown.load(Ordering::Acquire) || cancel.is_cancelled(turn_id) {
            return false;
        }
        match tx.try_send(pending) {
            Ok(()) => return true,
            Err(TrySendError::Full(returned)) => {
                pending = returned;
                thread::sleep(WORKER_POLL_SLICE);
            }
            Err(TrySendError::Disconnected(_)) => return false,
        }
    }
}

/// Startup attachment for a session speech worker.
#[doc(hidden)]
pub struct TtsWorkerInit {
    playback_slice_ms: u32,
    pronunciation_lexicon: PronunciationLexicon,
    rx: Receiver<TtsCommand>,
    playback_tx: SyncSender<PlaybackCommand>,
    coord_tx: mpsc::Sender<CoordMsg>,
    cancel: ActiveTurnCancel,
    shutdown: Arc<AtomicBool>,
}

/// Source of the session speech worker. Ordinary sendable engines start with
/// the coordinator, while prepared speech can initialize before capture opens.
#[doc(hidden)]
pub trait TtsWorkerSource: Send + 'static {
    /// Attach the session channels and return the worker's join handle.
    ///
    /// # Errors
    ///
    /// Returns a port error if the worker cannot start or attach.
    fn start(self, init: TtsWorkerInit) -> Result<JoinHandle<()>, PortError>;
}

impl<T: TtsEngine + Send + 'static> TtsWorkerSource for T {
    fn start(self, init: TtsWorkerInit) -> Result<JoinHandle<()>, PortError> {
        spawn_tts_worker(move || Ok(self))?.start(init)
    }
}

pub(crate) struct PreparedTts {
    attach: Option<mpsc::Sender<TtsWorkerInit>>,
    handle: Option<JoinHandle<()>>,
}

impl TtsWorkerSource for PreparedTts {
    fn start(mut self, init: TtsWorkerInit) -> Result<JoinHandle<()>, PortError> {
        let attached = self
            .attach
            .take()
            .is_some_and(|sender| sender.send(init).is_ok());
        if !attached {
            return Err(PortError::Failed(
                "TTS worker exited before attaching".to_owned(),
            ));
        }
        self.handle
            .take()
            .ok_or_else(|| PortError::Failed("missing TTS worker handle".to_owned()))
    }
}

impl Drop for PreparedTts {
    fn drop(&mut self) {
        drop(self.attach.take());
        if let Some(handle) = self.handle.take() {
            drop(handle.join());
        }
    }
}

pub(crate) fn spawn_tts_worker<T: TtsEngine>(
    initialize: impl FnOnce() -> Result<T, PortError> + Send + 'static,
) -> Result<PreparedTts, PortError> {
    spawn_tts_worker_with_aligner((voice_core::Language::default(), Vec::new()), move || {
        initialize().map(|tts| (tts, None))
    })
}

type Aligner = Option<Box<dyn WordAligner>>;

pub(crate) fn spawn_tts_worker_with_aligner<T: TtsEngine>(
    languages: (voice_core::Language, Vec<voice_core::Language>),
    initialize: impl FnOnce() -> Result<(T, Aligner), PortError> + Send + 'static,
) -> Result<PreparedTts, PortError> {
    let (ready_tx, ready_rx) = mpsc::sync_channel(0);
    let (attach, attach_rx) = mpsc::channel();
    let handle = thread::Builder::new()
        .name("voice-tts".to_owned())
        .spawn(move || match initialize() {
            Ok((tts, aligner)) => {
                if ready_tx.send(Ok(())).is_ok()
                    && let Ok(init) = attach_rx.recv()
                {
                    run_tts_worker(tts, aligner, &languages, init);
                }
            }
            Err(err) => {
                drop(ready_tx.send(Err(err)));
            }
        })
        .map_err(|err| PortError::Failed(format!("failed to spawn TTS worker thread: {err}")))?;
    let prepared = PreparedTts {
        attach: Some(attach),
        handle: Some(handle),
    };
    ready_rx
        .recv()
        .map_err(|err| PortError::Failed(format!("TTS worker exited during startup: {err}")))??;
    Ok(prepared)
}

#[expect(
    clippy::too_many_lines,
    reason = "keep synthesis, chunk handoff and settlement in one worker loop"
)]
fn run_tts_worker(
    mut tts: impl TtsEngine,
    mut aligner: Aligner,
    languages: &(voice_core::Language, Vec<voice_core::Language>),
    init: TtsWorkerInit,
) {
    let TtsWorkerInit {
        playback_slice_ms,
        pronunciation_lexicon,
        rx,
        playback_tx,
        coord_tx,
        cancel,
        shutdown,
    } = init;
    let mut first_audio_sent_for: Option<TurnId> = None;
    let mut phrase_id = 0_u64;
    while let Ok(cmd) = rx.recv() {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        match cmd {
            TtsCommand::SpeakClause {
                turn_id,
                text,
                starts_sentence,
            } => {
                if cancel.is_cancelled(turn_id) {
                    continue;
                }
                let spoken_text = pronunciation_lexicon.rewrite(&text);
                phrase_id = phrase_id.saturating_add(1);
                let mut timing = aligner.is_some().then(|| {
                    let (language, alternatives) = languages;
                    IncrementalAligner::new(&text, language.for_text(&spoken_text, alternatives))
                });
                let mut phrase = Some((
                    phrase_id,
                    HeardPhrase {
                        turn_id,
                        text: text.clone(),
                        starts_sentence,
                    },
                ));
                let send_words = |words: Vec<NewlyTimedWord>| {
                    if !words.is_empty() {
                        let _: bool = send_playback_cancellable(
                            &playback_tx,
                            PlaybackCommand::WordsTimed {
                                turn_id,
                                phrase_id,
                                words,
                            },
                            turn_id,
                            &cancel,
                            &shutdown,
                        );
                    }
                };
                let mut on_chunk = |chunk: AudioChunk| {
                    if shutdown.load(Ordering::Acquire)
                        || cancel.is_cancelled(turn_id)
                        || chunk.pcm.is_empty()
                    {
                        return;
                    }
                    if first_audio_sent_for != Some(turn_id) {
                        first_audio_sent_for = Some(turn_id);
                        drop(coord_tx.send(CoordMsg::TtsFirstAudio { turn_id }));
                    }
                    let slice_len = slice_samples_for_rate(chunk.sample_rate_hz, playback_slice_ms);
                    for slice in chunk.pcm.chunks(slice_len) {
                        let out_chunk = AudioChunk {
                            pcm: slice.to_vec(),
                            sample_rate_hz: chunk.sample_rate_hz,
                        };
                        if !send_playback_cancellable(
                            &playback_tx,
                            PlaybackCommand::WriteChunk {
                                turn_id,
                                chunk: out_chunk,
                                phrase: phrase.take(),
                            },
                            turn_id,
                            &cancel,
                            &shutdown,
                        ) {
                            return;
                        }
                    }
                    if !cancel.is_cancelled(turn_id)
                        && !shutdown.load(Ordering::Acquire)
                        && let (Some(timing), Some(aligner)) = (&mut timing, &mut aligner)
                    {
                        send_words(timing.push(aligner.as_mut(), &chunk.pcm, chunk.sample_rate_hz));
                    }
                };
                match tts.synthesize_clause(turn_id, &spoken_text, &cancel, &mut on_chunk) {
                    Ok(()) => {
                        if let Some(timing) = &mut timing {
                            send_words(timing.finish());
                        }
                    }
                    Err(PortError::Cancelled) => {}
                    Err(err) => {
                        if !cancel.is_cancelled(turn_id) {
                            drop(coord_tx.send(CoordMsg::TurnFailed {
                                turn_id,
                                reason: err.to_string(),
                            }));
                        }
                    }
                }
            }
            TtsCommand::EndTurnAudio {
                turn_id,
                generation,
            } => {
                if first_audio_sent_for == Some(turn_id) {
                    first_audio_sent_for = None;
                }
                if cancel.is_cancelled(turn_id) {
                    continue;
                }
                let _: bool = send_playback_cancellable(
                    &playback_tx,
                    PlaybackCommand::EndTurnAudio {
                        turn_id,
                        generation,
                    },
                    turn_id,
                    &cancel,
                    &shutdown,
                );
            }
        }
    }
}

fn spawn_playback_worker<P>(
    mut playback: P,
    playback_slice_ms: u32,
    write_timeout: Duration,
    rx: Receiver<PlaybackCommand>,
    coord_tx: mpsc::Sender<CoordMsg>,
    cancel: ActiveTurnCancel,
    shutdown: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, PortError>
where
    P: AudioPlaybackHalf,
{
    thread::Builder::new()
        .name("voice-playback".to_owned())
        .spawn(move || {
            let mut sync_dac_sent_for: Option<TurnId> = None;
            while let Ok(cmd) = rx.recv() {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                match cmd {
                    PlaybackCommand::WriteChunk {
                        turn_id,
                        chunk,
                        mut phrase,
                    } => {
                        if cancel.is_cancelled(turn_id) || chunk.pcm.is_empty() {
                            continue;
                        }
                        let slice_len =
                            slice_samples_for_rate(chunk.sample_rate_hz, playback_slice_ms);
                        for slice in chunk.pcm.chunks(slice_len) {
                            if shutdown.load(Ordering::Acquire) || cancel.is_cancelled(turn_id) {
                                break;
                            }
                            let sub_chunk = AudioChunk {
                                pcm: slice.to_vec(),
                                sample_rate_hz: chunk.sample_rate_hz,
                            };
                            // Read before the phrase's first write: where its audio starts.
                            let start_position =
                                phrase.as_ref().and_then(|_| playback.enqueued_samples());
                            match playback.write_playback_slice(turn_id, &sub_chunk, write_timeout)
                            {
                                Ok(sync_dac) => {
                                    if let Some((id, phrase)) = phrase.take() {
                                        drop(
                                            coord_tx.send(CoordMsg::PhraseQueued(PlaybackPhrase {
                                                id,
                                                heard: phrase,
                                                start: start_position,
                                                samples_per_second: u64::from(
                                                    playback.playback_sample_rate_hz(),
                                                )
                                                .saturating_mul(u64::from(
                                                    playback.playback_channels(),
                                                )),
                                                reported_end: 0,
                                                words: VecDeque::new(),
                                            })),
                                        );
                                    }
                                    if sync_dac && sync_dac_sent_for != Some(turn_id) {
                                        sync_dac_sent_for = Some(turn_id);
                                        drop(coord_tx.send(CoordMsg::DacFirstSample { turn_id }));
                                    }
                                }
                                Err(PortError::Cancelled) => break,
                                Err(err) => {
                                    if !cancel.is_cancelled(turn_id) {
                                        drop(coord_tx.send(CoordMsg::TurnFailed {
                                            turn_id,
                                            reason: err.to_string(),
                                        }));
                                    }
                                    break;
                                }
                            }
                        }
                    }
                    PlaybackCommand::WordsTimed {
                        turn_id,
                        phrase_id,
                        words,
                    } => {
                        if !cancel.is_cancelled(turn_id) {
                            drop(coord_tx.send(CoordMsg::WordsTimed {
                                turn_id,
                                phrase_id,
                                words,
                            }));
                        }
                    }
                    PlaybackCommand::EndTurnAudio {
                        turn_id,
                        generation,
                    } => {
                        if cancel.is_cancelled(turn_id) {
                            continue;
                        }
                        drop(coord_tx.send(CoordMsg::PlaybackEnqueuedAll {
                            turn_id,
                            generation,
                            target_enqueued_samples: playback.enqueued_samples(),
                        }));
                    }
                }
            }
        })
        .map_err(|err| PortError::Failed(format!("failed to spawn playback worker thread: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SampleCounter(u64);
    impl AudioCaptureHalf for SampleCounter {
        fn capture_sample_rate_hz(&self) -> u32 {
            16_000
        }
        fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError> {
            Ok(None)
        }
        fn flush_playback(&mut self, _: TurnId) -> Result<(), PortError> {
            Ok(())
        }
        fn consumed_samples(&self) -> Option<u64> {
            Some(self.0)
        }
    }

    struct UnusedVad;
    impl VadPort for UnusedVad {
        fn info(&self) -> voice_core::ports::VadInfo {
            voice_core::ports::VadInfo {
                sample_rate: 16_000,
                frame_samples: 512,
            }
        }
        fn feed(&mut self, _: &[f32]) -> Result<voice_core::ports::VadFrames, PortError> {
            Err(PortError::Failed("VAD should not be called".to_owned()))
        }
        fn flush(&mut self) {}
        fn reset(&mut self) {}
    }

    #[derive(Default)]
    struct CaptionTrace(Vec<(String, Option<std::ops::Range<usize>>)>);
    impl TelemetryObserver for CaptionTrace {
        fn on_turn_report(&mut self, _: &TurnReport) {}
        fn on_phrase_heard(&mut self, phrase: &HeardPhrase) {
            self.0.push((phrase.text.clone(), None));
        }
        fn on_word_heard(&mut self, word: &HeardWord) {
            self.0.push((String::new(), Some(word.range.clone())));
        }
    }

    fn caption_coordinator(
        coord_rx: Receiver<CoordMsg>,
    ) -> CoordinatorState<SampleCounter, UnusedVad, crate::MonotonicClock, CaptionTrace> {
        let turn_id = TurnId::new(1);
        let config = VoiceEngineConfig::default();
        let clock = crate::MonotonicClock::new();
        let mut state = CoordinatorState {
            session: Session::new(config.session).expect("valid session"),
            config,
            capture: SampleCounter(0),
            vad: UnusedVad,
            clock,
            observer: CaptionTrace::default(),
            cancel: ActiveTurnCancel::new(),
            shutdown: Arc::new(AtomicBool::new(false)),
            asr_llm_tx: None,
            tts_tx: None,
            coord_rx,
            outbound_clauses: VecDeque::new(),
            capture_fifo: VecDeque::new(),
            vad_pending_frames: VecDeque::new(),
            active_turn_id: None,
            active_user_transcript: None,
            active_assistant_text: String::new(),
            reported_dac_first_sample: false,
            segment_audio_dispatched: false,
            audio_generation: 0,
            pending_drain: None,
            waiting_phrases: VecDeque::new(),
            active_phrase: None,
            reports: Vec::new(),
            completed_turns: 0,
            interrupted_turns: 0,
            failed_turns: 0,
            empty_transcript_turns: 0,
            saw_capture_chunk: false,
            capture_closed: false,
        };
        for speech_prob in [1.0; 12].into_iter().chain([0.0; 32]) {
            let actions = state.apply_session_event(SessionEvent::VadFrame {
                samples: vec![0.1; 512],
                speech_prob,
            });
            state.dispatch_actions(actions).expect("drive session");
        }
        assert_eq!(state.session.state().active_turn_id(), Some(turn_id));
        state
    }

    #[test]
    fn coordinator_reports_words_between_phrase_starts_and_stops_on_cancel() {
        let turn_id = TurnId::new(1);
        let mut state = caption_coordinator(mpsc::channel().1);
        for (id, start, text) in [(1, 100, "one two three"), (2, 180, "four five")] {
            state
                .handle_coord_msg(CoordMsg::PhraseQueued(PlaybackPhrase {
                    id,
                    heard: HeardPhrase {
                        turn_id,
                        text: text.to_owned(),
                        starts_sentence: true,
                    },
                    start: Some(start),
                    samples_per_second: 1_000,
                    reported_end: 0,
                    words: VecDeque::new(),
                }))
                .expect("queue phrase");
        }
        state.capture.0 = 120;
        state.add_timed_words(
            turn_id,
            1,
            vec![
                NewlyTimedWord {
                    range: 0..3,
                    start: Duration::from_millis(10),
                },
                NewlyTimedWord {
                    range: 4..7,
                    start: Duration::from_millis(30),
                },
                NewlyTimedWord {
                    range: 8..13,
                    start: Duration::from_millis(90),
                },
            ],
        );
        state.add_timed_words(
            turn_id,
            2,
            vec![
                NewlyTimedWord {
                    range: 0..4,
                    start: Duration::from_millis(30),
                },
                NewlyTimedWord {
                    range: 5..9,
                    start: Duration::from_millis(50),
                },
            ],
        );
        for consumed in [130, 211] {
            state.capture.0 = consumed;
            assert!(state.poll_playback_observations().expect("poll playback"));
        }
        state
            .dispatch_action(SessionAction::CancelTurn { turn_id })
            .expect("cancel playback");
        state.capture.0 = 250;
        assert!(
            !state
                .poll_playback_observations()
                .expect("poll after cancel")
        );
        assert_eq!(
            state.observer.0,
            [
                ("one two three".to_owned(), None),
                (String::new(), Some(4..7)),
                ("four five".to_owned(), None),
                (String::new(), Some(0..4)),
            ]
        );
    }

    struct StereoPlayback {
        pcm: mpsc::Sender<Vec<f32>>,
        enqueued: u64,
    }

    impl AudioPlaybackHalf for StereoPlayback {
        fn playback_sample_rate_hz(&self) -> u32 {
            1_000
        }
        fn playback_channels(&self) -> u16 {
            2
        }
        fn enqueued_samples(&self) -> Option<u64> {
            Some(self.enqueued)
        }
        fn write_playback_slice(
            &mut self,
            _: TurnId,
            chunk: &AudioChunk,
            _: Duration,
        ) -> Result<bool, PortError> {
            self.pcm
                .send(chunk.pcm.clone())
                .map_err(|err| PortError::Failed(err.to_string()))?;
            let samples = u64::try_from(chunk.pcm.len()).unwrap_or(u64::MAX);
            self.enqueued = self.enqueued.saturating_add(samples.saturating_mul(2));
            Ok(false)
        }
    }

    #[test]
    fn playback_reports_the_same_phrase_and_pcm_with_or_without_alignment() {
        for enabled in [false, true] {
            check_playback_alignment(
                enabled,
                "one two",
                Vec::new(),
                vec!["one", "two"],
                [0..3, 4..7],
            );
        }
    }

    #[cfg(feature = "japanese")]
    #[test]
    fn playback_aligns_a_japanese_clause_spoken_in_an_english_reply_session() {
        check_playback_alignment(
            true,
            "駅です",
            vec![voice_core::Language::Japanese],
            vec!["駅", "です"],
            [0..3, 3..9],
        );
    }

    #[expect(
        clippy::too_many_lines,
        reason = "drive synthesis, playback and observer on one timeline"
    )]
    fn check_playback_alignment(
        enabled: bool,
        text: &str,
        alternatives: Vec<voice_core::Language>,
        pieces: Vec<&'static str>,
        ranges: [std::ops::Range<usize>; 2],
    ) {
        struct Chunks;
        impl TtsEngine for Chunks {
            fn synthesize_clause(
                &mut self,
                _: TurnId,
                _: &str,
                _: &dyn CancelCheck,
                emit: &mut dyn FnMut(AudioChunk),
            ) -> Result<(), PortError> {
                for sample in [0.25, -0.25] {
                    emit(AudioChunk {
                        pcm: vec![sample; 320],
                        sample_rate_hz: 1_000,
                    });
                }
                Ok(())
            }
        }

        struct CheckAlignment(mpsc::Receiver<usize>, Vec<&'static str>);
        impl WordAligner for CheckAlignment {
            fn align(
                &mut self,
                pcm: &[f32],
                rate: u32,
                pieces: &[&str],
            ) -> Option<Vec<crate::align::PieceTime>> {
                assert_eq!(thread::current().name(), Some("voice-tts"));
                assert_eq!(
                    pcm.len(),
                    self.0
                        .recv_timeout(Duration::from_secs(2))
                        .expect("chunk already handed off")
                );
                assert_eq!(rate, 1_000);
                assert_eq!(pieces, self.1);
                let mut times = vec![crate::align::PieceTime {
                    start: Duration::from_millis(20),
                    end: Duration::from_millis(50),
                }];
                if pcm.len() == 640 {
                    times.push(crate::align::PieceTime {
                        start: Duration::from_millis(400),
                        end: Duration::from_millis(500),
                    });
                }
                Some(times)
            }
        }

        let turn_id = TurnId::new(1);
        let (handed_off, observed) = mpsc::channel();
        let worker = spawn_tts_worker_with_aligner(
            (voice_core::Language::English, alternatives),
            move || {
                let aligner: Aligner = enabled.then(|| -> Box<dyn WordAligner> {
                    Box::new(CheckAlignment(observed, pieces))
                });
                Ok((Chunks, aligner))
            },
        )
        .expect("initialize worker");
        let (tx, rx) = mpsc::channel();
        let (playback_tx, playback_rx) = mpsc::sync_channel(0);
        let (coord_tx, coord_rx) = mpsc::channel();
        let handle = worker
            .start(TtsWorkerInit {
                playback_slice_ms: 320,
                pronunciation_lexicon: PronunciationLexicon::default(),
                rx,
                playback_tx,
                coord_tx: coord_tx.clone(),
                cancel: ActiveTurnCancel::with_active(turn_id),
                shutdown: Arc::new(AtomicBool::new(false)),
            })
            .expect("attach worker");
        tx.send(TtsCommand::SpeakClause {
            turn_id,
            text: text.to_owned(),
            starts_sentence: true,
        })
        .expect("send speech");
        drop(tx);
        let (forward_tx, playback_commands) = mpsc::sync_channel(4);
        let (pcm, played) = mpsc::channel();
        let mut accumulated = 0_usize;
        for command in playback_rx {
            let pcm_len = match &command {
                PlaybackCommand::WriteChunk { chunk, .. } => Some(chunk.pcm.len()),
                PlaybackCommand::WordsTimed { .. } | PlaybackCommand::EndTurnAudio { .. } => None,
            };
            forward_tx
                .send(command)
                .expect("forward to playback worker");
            if let Some(pcm_len) = pcm_len.filter(|_| enabled) {
                accumulated = accumulated.saturating_add(pcm_len);
                handed_off
                    .send(accumulated)
                    .expect("acknowledge audio handoff");
            }
        }
        drop(forward_tx);
        handle.join().expect("TTS worker completed");
        let playback = spawn_playback_worker(
            StereoPlayback { pcm, enqueued: 100 },
            320,
            Duration::from_secs(1),
            playback_commands,
            coord_tx,
            ActiveTurnCancel::with_active(turn_id),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("start playback");
        playback.join().expect("playback worker completed");
        assert_eq!(
            played.into_iter().collect::<Vec<_>>(),
            [vec![0.25; 320], vec![-0.25; 320]]
        );

        let mut state = caption_coordinator(coord_rx);
        assert!(state.drain_coord_messages().expect("apply playback events"));
        let mut expected = vec![(text.to_owned(), None)];
        let [first, second] = ranges;
        for (consumed, event) in [
            (101, None),
            (140, None),
            (141, Some(first)),
            (900, None),
            (901, Some(second)),
        ] {
            state.capture.0 = consumed;
            let _: bool = state.poll_playback_observations().expect("poll playback");
            if enabled && let Some(range) = event {
                expected.push((String::new(), Some(range)));
            }
            assert_eq!(state.observer.0, expected);
        }
    }

    #[test]
    fn late_word_does_not_block_later_stereo_positions() {
        let mut phrase = PlaybackPhrase {
            id: 1,
            heard: HeardPhrase {
                turn_id: TurnId::new(1),
                text: "one two".to_owned(),
                starts_sentence: true,
            },
            start: Some(100),
            samples_per_second: 96_000,
            reported_end: 0,
            words: VecDeque::new(),
        };
        phrase.add_words(
            10_000,
            vec![
                NewlyTimedWord {
                    range: 0..3,
                    start: Duration::from_millis(100),
                },
                NewlyTimedWord {
                    range: 4..7,
                    start: Duration::from_millis(200),
                },
            ],
        );
        assert_eq!(phrase.words, VecDeque::from([(4..7, 19_300)]));
    }

    #[test]
    fn end_of_turn_pause_rounds_up_to_whole_frames() {
        for (pause_ms, frames) in [(288, 9), (289, 10), (300, 10), (1000, 32), (1, 1)] {
            let config = VoiceEngineConfig::default().with_end_of_turn_pause_ms(pause_ms);
            assert_eq!(
                config.session.silence_hysteresis_frames, frames,
                "{pause_ms} ms"
            );
        }
    }

    #[test]
    fn default_end_of_turn_pause_is_the_default_config() {
        assert_eq!(
            VoiceEngineConfig::default().with_end_of_turn_pause_ms(DEFAULT_END_OF_TURN_PAUSE_MS),
            VoiceEngineConfig::default()
        );
    }

    #[test]
    fn end_of_turn_pause_changes_only_the_silence_frames() {
        let mut config = VoiceEngineConfig::default().with_end_of_turn_pause_ms(1000);
        config.session.silence_hysteresis_frames = 9;
        assert_eq!(config, VoiceEngineConfig::default());
    }

    #[test]
    fn zero_end_of_turn_pause_or_frame_length_is_handled() {
        let err = VoiceEngineConfig::default()
            .with_end_of_turn_pause_ms(0)
            .validate()
            .expect_err("a zero pause is invalid");
        assert!(
            err.to_string().contains("silence_hysteresis_frames"),
            "{err}"
        );

        let mut config = VoiceEngineConfig::default();
        config.session.frame_samples = 0;
        assert!(config.with_end_of_turn_pause_ms(1000).validate().is_err());
    }

    #[test]
    fn prepared_tts_warms_silently_on_its_worker_and_reuses_one_engine() {
        use std::rc::Rc;

        struct TestTts {
            calls: Rc<std::cell::Cell<u8>>,
            events: mpsc::Sender<(u8, String)>,
        }
        impl TtsEngine for TestTts {
            fn synthesize_clause(
                &mut self,
                _: TurnId,
                text: &str,
                _: &dyn CancelCheck,
                on_chunk: &mut dyn FnMut(AudioChunk),
            ) -> Result<(), PortError> {
                assert_eq!(thread::current().name(), Some("voice-tts"));
                let next = self.calls.get() + 1;
                self.calls.set(next);
                self.events
                    .send((next, text.to_owned()))
                    .expect("observe synthesis");
                on_chunk(AudioChunk {
                    pcm: vec![0.25],
                    sample_rate_hz: 24_000,
                });
                Ok(())
            }
        }
        let turn = TurnId::new(1);
        let (events, observed) = mpsc::channel();
        let prepared = spawn_tts_worker(move || {
            assert_eq!(thread::current().name(), Some("voice-tts"));
            events.send((0, "load".to_owned())).expect("observe load");
            let mut tts = TestTts {
                calls: Rc::default(),
                events,
            };
            tts.synthesize_clause(
                turn,
                "Ready.",
                &ActiveTurnCancel::with_active(turn),
                &mut |_| {},
            )?;
            Ok(tts)
        })
        .expect("ready");
        assert_eq!(observed.try_recv().expect("loaded"), (0, "load".to_owned()));
        assert_eq!(
            observed.try_recv().expect("warmed"),
            (1, "Ready.".to_owned())
        );

        let (tx, rx) = mpsc::channel();
        let (playback_tx, playback_rx) = mpsc::sync_channel(4);
        let (coord_tx, _coord_rx) = mpsc::channel();
        let worker = prepared
            .start(TtsWorkerInit {
                playback_slice_ms: 10,
                pronunciation_lexicon: PronunciationLexicon::default(),
                rx,
                playback_tx,
                coord_tx,
                cancel: ActiveTurnCancel::with_active(turn),
                shutdown: Arc::new(AtomicBool::new(false)),
            })
            .expect("attach worker");
        assert!(matches!(
            playback_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        for text in ["First clause.", "Second clause."] {
            tx.send(TtsCommand::SpeakClause {
                turn_id: turn,
                text: text.to_owned(),
                starts_sentence: true,
            })
            .expect("send clause");
        }
        drop(tx);
        worker.join().expect("worker stopped");
        assert_eq!(
            observed.try_recv().expect("first clause"),
            (2, "First clause.".to_owned())
        );
        assert_eq!(
            observed.try_recv().expect("second clause"),
            (3, "Second clause.".to_owned())
        );
        assert_eq!(playback_rx.try_iter().count(), 2);
    }

    #[test]
    fn voice_engine_config_validates_all_fields() {
        assert!(
            VoiceEngineConfig::default().validate().is_ok(),
            "default VoiceEngineConfig must validate"
        );

        let bad_tts = VoiceEngineConfig {
            tts_queue_capacity: 0,
            ..VoiceEngineConfig::default()
        };
        assert!(
            matches!(bad_tts.validate(), Err(PortError::Failed(_))),
            "zero tts_queue_capacity must fail"
        );

        let bad_playback = VoiceEngineConfig {
            playback_queue_capacity: 0,
            ..VoiceEngineConfig::default()
        };
        assert!(
            matches!(bad_playback.validate(), Err(PortError::Failed(_))),
            "zero playback_queue_capacity must fail"
        );

        let bad_slice = VoiceEngineConfig {
            playback_slice_ms: 0,
            ..VoiceEngineConfig::default()
        };
        assert!(
            matches!(bad_slice.validate(), Err(PortError::Failed(_))),
            "zero playback_slice_ms must fail"
        );

        let bad_timeout = VoiceEngineConfig {
            playback_write_timeout: Duration::ZERO,
            ..VoiceEngineConfig::default()
        };
        assert!(
            matches!(bad_timeout.validate(), Err(PortError::Failed(_))),
            "zero playback_write_timeout must fail"
        );

        let bad_poll = VoiceEngineConfig {
            poll_interval: Duration::ZERO,
            ..VoiceEngineConfig::default()
        };
        assert!(
            matches!(bad_poll.validate(), Err(PortError::Failed(_))),
            "zero poll_interval must fail"
        );

        let bad_turns = VoiceEngineConfig {
            max_turns: Some(0),
            ..VoiceEngineConfig::default()
        };
        assert!(
            matches!(bad_turns.validate(), Err(PortError::Failed(_))),
            "Some(0) max_turns must fail"
        );
    }
}
