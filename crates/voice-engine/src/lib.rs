//! Runtime adapters bridging `voice-core` to monotonic clocks, event recording,
//! full-duplex audio, cancellation, speech VAD/ASR, streaming LLM, native TTS,
//! multi-threaded `VoiceEngine` orchestration, latency telemetry, replay, persistent
//! session logging, custom vocabulary/pronunciation lexicons, and CLI wiring.
//!
//! [`PhraseSpeaker`] speaks exact text with the same TTS model and nothing else. Everything that
//! belongs to a conversation sits behind the `conversation` feature, on by default; an app that
//! only wants speech turns default features off and compiles neither Scriber nor Talos.
//!
//! The `japanese` feature, off by default and independent of `conversation`, adds
//! `split_japanese`: the words of Japanese text and the reading of each kanji part.

#[cfg(any(feature = "conversation", test))]
mod align;
#[cfg(feature = "conversation")]
pub mod audio;
pub mod cancel;
#[cfg(feature = "conversation")]
pub mod cli;
#[cfg(feature = "conversation")]
pub mod desktop;
#[cfg(feature = "conversation")]
pub mod engine;
#[cfg(feature = "japanese")]
pub mod japanese;
#[cfg(feature = "conversation")]
pub mod llm;
pub mod phrase;
#[cfg(feature = "conversation")]
pub mod replay;
#[cfg(feature = "conversation")]
pub mod session_log;
#[cfg(feature = "conversation")]
pub mod speech;
#[cfg(feature = "conversation")]
pub mod telemetry;
pub mod tts;
#[cfg(feature = "conversation")]
pub mod vocab;

use std::time::Instant;

#[cfg(feature = "conversation")]
pub use audio::{
    CpalCapture, CpalDuplexAudio, CpalPlayback, DuplexAudioConfig, DuplexCapture, DuplexPipeline,
    DuplexPlayback,
};
pub use cancel::ActiveTurnCancel;
#[cfg(feature = "conversation")]
pub use cli::{
    CliArgs, CliMode, McpCliServer, build_live_config, build_live_config_with_provider, run_cli,
    run_from_env,
};
#[cfg(feature = "conversation")]
pub use desktop::{
    AudioLevelSource, LiveConfig, LiveObserver, LiveSession, LiveStopper, start_live,
};
#[cfg(feature = "conversation")]
pub use engine::{
    AudioCaptureHalf, AudioPlaybackHalf, DEFAULT_END_OF_TURN_PAUSE_MS, EnginePorts, EngineSummary,
    VoiceEngine, VoiceEngineConfig, VoiceEngineHandle,
};
#[cfg(feature = "japanese")]
pub use japanese::{JapanesePart, JapaneseWord, split_japanese};
#[cfg(feature = "conversation")]
pub use llm::{
    AnthropicProviderConfig, BinaryClassifier, ClassifierPrediction, ConfidenceGatedRouter,
    DEFAULT_LOCAL_CONFIDENCE_THRESHOLD, DEFAULT_MAX_RECENT_TURNS, DEFAULT_MAX_SCRIPT_OUTPUT_BYTES,
    DEFAULT_MAX_VAMP_TOKENS, DEFAULT_PYTHON_BIN, DEFAULT_ROUTER_CONNECT_TIMEOUT,
    DEFAULT_ROUTER_OLLAMA_MODEL, DEFAULT_ROUTER_READ_TIMEOUT, DEFAULT_ROUTER_TIMEOUT,
    DEFAULT_SCRIPT_TIMEOUT, DEFAULT_TALOS_COMPACT_KEEP_RECENT_MESSAGES,
    DEFAULT_TALOS_COMPACT_THRESHOLD_PCT, DEFAULT_TALOS_MAX_ITERATIONS,
    DEFAULT_TALOS_MCP_CONNECT_TIMEOUT, DEFAULT_TALOS_NUM_CTX, DEFAULT_TALOS_SESSION_ID,
    DEFAULT_VAMP_DELAY, DEFAULT_VAMP_TIMEOUT, Effort, EscalationRouter, EscalationTurnOutcome,
    EscalationTurnTelemetry, ExecutedTier, FRONTIER_AFTER_VAMP_INSTRUCTION, FRONTIER_FALLBACK_NOTE,
    FrontierConfig, FrontierEvent, FrontierMode, FrontierProvider, LlmBackend,
    MAX_LLM_VOCAB_HINT_CHARS, MAX_LLM_VOCAB_TERMS, MAX_ROUTER_TIMEOUT, MAX_SCRIPT_TIMEOUT,
    McpConnectReport, McpServerConfig, OLLAMA_CLOUD_MODELS, OllamaBinaryClassifier, OllamaConfig,
    OllamaLlmClient, OllamaRouterConfig, OllamaVampConfig, OllamaVampGenerator, OrderedDeltaBuffer,
    ProductionLlmClient, ProductionLlmConfig, RUN_SCRIPT_TOOL_NAME, RouteDecision, RouteSource,
    RouterConfig, RouterEvalReport, RouterEvalTurn, RoutingInput, RoutingOutcome, RunScriptConfig,
    RunScriptTool, TalosConfig, TalosLlmClient, TalosProvider, ThinkLevel, TranslationConfig,
    TranslationLlmClient, VampConfig, VampCoordinator, VampGenerator, VampPrompt, VampPromptKind,
    VampSegmentKind, VampTriggerMode, VampTurnOutcome, VampUtterance, build_neutral_opener_prompt,
    build_tool_status_beat_prompt, build_vamp_prompt, classify_fast_path, evaluate_session_jsonl,
    list_chat_models,
};
pub use phrase::{PhraseRequest, PhraseSpeaker, PhraseSpeakerState};
#[cfg(feature = "conversation")]
pub use replay::{
    DecodedWav, ReplayDuplexAudio, ReplaySummary, decode_wav_bytes_to_16khz_mono,
    decode_wav_to_16khz_mono, encode_pcm16_wav, run_replay_file_with_ports, run_replay_with_ports,
};
#[cfg(feature = "conversation")]
pub use session_log::{
    LoggedSessionState, McpConnectStatus, Pcm16WavWriter, RecordingCaptureHalf,
    SESSION_LOG_SCHEMA_VERSION, SessionLog, SessionLogObserver, SessionLogRecord, SessionLogWriter,
    SessionMetadata,
};
#[cfg(feature = "conversation")]
pub use speech::{
    ArtifactSpec, DeviceBackend, DeviceSelection, InstallOutcome, ModelInstallState,
    PARAKEET_MODEL, SILERO_VAD_BYTES, SILERO_VAD_CREDIT, SILERO_VAD_FILENAME, SILERO_VAD_LICENSE,
    SILERO_VAD_NAME, SILERO_VAD_SHA256, SPEECH_SAMPLE_RATE_HZ, SileroVad, Source, SpeechModel,
    SpeechTranscriber, aligner_download_size, aligner_model_dir, download_aligner,
    download_recognizer, ensure_artifact, ensure_artifact_with, ensure_parakeet, ensure_silero_vad,
    parakeet_source, parakeet_spec, recognizer_download_size, recognizer_for, speech_credits,
    verify_model_artifact, verify_parakeet, verify_silero_vad,
};
#[cfg(feature = "conversation")]
pub use telemetry::{
    ChannelTelemetryObserver, HeardPhrase, HeardWord, NoopTelemetryObserver, TelemetryFormat,
    TelemetryObserver, TurnReport, TurnReportOutcome, VecTelemetryObserver, WriteTelemetryObserver,
};
pub use tts::MlxTtsConfig;
#[cfg(target_os = "macos")]
pub use tts::NativeQwen3Tts;
pub use tts::{TtsCheckpoint, list_tts_checkpoints};
#[cfg(feature = "conversation")]
pub use vocab::{
    DEFAULT_VOCAB_FILENAME, PronunciationLexicon, VocabConfig, VocabSource,
    normalize_vocabulary_terms, resolve_vocab_source,
};
use voice_core::ports::{Clock, EventSink};
use voice_core::{
    ConfigError, ResponderEvent, Session, SessionAction, SessionConfig, SessionEvent, SessionState,
    TurnTimings,
};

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
    /// Creates a new runner in [`SessionState::Idle`] from `config`.
    ///
    /// # Errors
    ///
    /// Propagates any [`ConfigError`] returned by [`Session::new`].
    pub fn new(config: SessionConfig) -> Result<Self, ConfigError> {
        Ok(Self {
            session: Session::new(config)?,
            clock: MonotonicClock::new(),
            sink: VecEventSink::new(),
        })
    }

    /// Creates a new runner using [`SessionConfig::default`].
    #[must_use]
    pub fn with_default_config() -> Self {
        Self {
            session: Session::with_default_config(),
            clock: MonotonicClock::new(),
            sink: VecEventSink::new(),
        }
    }

    /// Applies `event` through the underlying [`Session`] and returns emitted [`SessionAction`]s.
    pub fn apply(&mut self, event: SessionEvent) -> Vec<SessionAction> {
        self.session
            .handle_event(event, &self.clock, &mut self.sink)
    }

    /// Returns the active [`SessionConfig`].
    #[must_use]
    pub const fn config(&self) -> SessionConfig {
        self.session.config()
    }

    /// Returns the current [`SessionState`].
    #[must_use]
    pub const fn state(&self) -> SessionState {
        self.session.state()
    }

    /// Returns all transitions recorded by this runner.
    #[must_use]
    pub fn events(&self) -> &[TransitionRecord] {
        self.sink.events()
    }

    /// Returns the [`TurnTimings`] from the most recently completed turn, if any.
    #[must_use]
    pub const fn last_timings(&self) -> Option<TurnTimings> {
        self.session.last_timings()
    }
}

impl Default for EngineRunner {
    fn default() -> Self {
        Self::with_default_config()
    }
}

/// Executes a single deterministic smoke turn and returns the final [`SessionState`].
///
/// # Errors
///
/// Propagates any [`ConfigError`] returned by [`EngineRunner::new`].
pub fn run_smoke_turn() -> Result<SessionState, ConfigError> {
    let config = SessionConfig::default();
    let frame_samples = config.frame_samples;
    let onset_frames = config.onset_voiced_frames;
    let silence_frames = config.silence_hysteresis_frames;
    let mut runner = EngineRunner::new(config)?;

    for _ in 0..onset_frames {
        drop(runner.apply(SessionEvent::VadFrame {
            samples: vec![0.1; frame_samples],
            speech_prob: 0.9,
        }));
    }

    let mut commit_actions = Vec::new();
    for _ in 0..silence_frames {
        commit_actions = runner.apply(SessionEvent::VadFrame {
            samples: vec![0.0; frame_samples],
            speech_prob: 0.0,
        });
    }

    if let Some(SessionAction::TranscribeUtterance { turn_id, .. }) = commit_actions.first() {
        let turn_id = *turn_id;
        drop(runner.apply(SessionEvent::TranscriptReady {
            turn_id,
            text: "Hello voice engine".to_owned(),
        }));
        drop(runner.apply(SessionEvent::Responder {
            turn_id,
            event: ResponderEvent::TextDelta("Hello back.".to_owned()),
        }));
        drop(runner.apply(SessionEvent::TtsFirstAudio { turn_id }));
        drop(runner.apply(SessionEvent::DacFirstSample { turn_id }));
        drop(runner.apply(SessionEvent::Responder {
            turn_id,
            event: ResponderEvent::TurnComplete,
        }));
        drop(runner.apply(SessionEvent::PlaybackDrained { turn_id }));
    }

    Ok(runner.state())
}

#[cfg(test)]
mod tests {
    use voice_core::TurnOutcome;

    use super::*;

    #[test]
    fn engine_runner_drives_full_turn() {
        let mut runner = EngineRunner::default();
        assert_eq!(
            runner.state(),
            SessionState::Idle,
            "runner should start Idle"
        );

        let cfg = runner.config();
        for _ in 0..cfg.onset_voiced_frames {
            let actions = runner.apply(SessionEvent::VadFrame {
                samples: vec![0.2; cfg.frame_samples],
                speech_prob: 0.95,
            });
            assert!(actions.is_empty(), "onset emits no actions");
        }
        assert_eq!(
            runner.state(),
            SessionState::UserSpeaking,
            "expected UserSpeaking after onset"
        );

        let mut commit_actions = Vec::new();
        for _ in 0..cfg.silence_hysteresis_frames {
            commit_actions = runner.apply(SessionEvent::VadFrame {
                samples: vec![0.0; cfg.frame_samples],
                speech_prob: 0.0,
            });
        }
        let turn_id = match commit_actions.first() {
            Some(SessionAction::TranscribeUtterance { turn_id, .. }) => *turn_id,
            other => panic!("expected TranscribeUtterance, got {other:?}"),
        };
        assert_eq!(
            runner.state(),
            SessionState::Thinking { turn_id },
            "expected Thinking after silence hysteresis"
        );

        let start = runner.apply(SessionEvent::TranscriptReady {
            turn_id,
            text: "Test turn".to_owned(),
        });
        assert!(
            matches!(start.as_slice(), [SessionAction::StartResponse { .. }]),
            "TranscriptReady emits StartResponse"
        );
        let speak = runner.apply(SessionEvent::Responder {
            turn_id,
            event: ResponderEvent::TextDelta("Okay.".to_owned()),
        });
        assert!(
            matches!(speak.as_slice(), [SessionAction::SpeakClause { .. }]),
            "TextDelta emits SpeakClause"
        );
        drop(runner.apply(SessionEvent::TtsFirstAudio { turn_id }));
        assert_eq!(
            runner.state(),
            SessionState::Speaking { turn_id },
            "expected Speaking after TtsFirstAudio"
        );
        drop(runner.apply(SessionEvent::DacFirstSample { turn_id }));
        drop(runner.apply(SessionEvent::Responder {
            turn_id,
            event: ResponderEvent::TurnComplete,
        }));
        let finished = runner.apply(SessionEvent::PlaybackDrained { turn_id });
        assert!(
            matches!(
                finished.as_slice(),
                [SessionAction::TurnFinished {
                    outcome: TurnOutcome::Completed,
                    ..
                }]
            ),
            "PlaybackDrained completes smoke turn"
        );
        assert_eq!(runner.state(), SessionState::Idle, "expected Idle");
        assert_eq!(runner.events().len(), 4, "four transitions recorded");
        assert_eq!(
            runner.events()[0].previous,
            SessionState::Idle,
            "first transition started from Idle"
        );
        assert!(
            runner.last_timings().is_some(),
            "completed turn records timings"
        );
    }

    /// Feeds `count` frames of one kind and returns every action with the 1-based frame it came on.
    #[cfg(feature = "conversation")]
    fn feed(
        runner: &mut EngineRunner,
        speech_prob: f32,
        count: usize,
    ) -> Vec<(usize, SessionAction)> {
        let frame_samples = runner.config().frame_samples;
        (1..=count)
            .flat_map(|frame| {
                runner
                    .apply(SessionEvent::VadFrame {
                        samples: vec![0.1; frame_samples],
                        speech_prob,
                    })
                    .into_iter()
                    .map(move |action| (frame, action))
            })
            .collect()
    }

    #[cfg(feature = "conversation")]
    #[test]
    fn a_longer_end_of_turn_pause_keeps_a_paused_sentence_as_one_turn() {
        let config = VoiceEngineConfig::default().with_end_of_turn_pause_ms(1000);
        let mut runner = EngineRunner::new(config.session).expect("valid session config");
        let voiced = config.session.onset_voiced_frames;

        assert!(feed(&mut runner, 0.95, voiced).is_empty(), "no action yet");
        assert!(feed(&mut runner, 0.0, 22).is_empty(), "704 ms pause");
        assert!(feed(&mut runner, 0.95, voiced).is_empty(), "no action yet");
        let actions = feed(&mut runner, 0.0, 32);

        let [(32, SessionAction::TranscribeUtterance { pcm, .. })] = actions.as_slice() else {
            panic!("expected one TranscribeUtterance on the last frame, got {actions:?}");
        };
        let frames_fed = voiced + 22 + voiced + 32;
        assert_eq!(pcm.len(), frames_fed * config.session.frame_samples);
    }

    #[cfg(feature = "conversation")]
    #[test]
    fn the_default_end_of_turn_pause_commits_on_the_ninth_silent_frame() {
        let config = VoiceEngineConfig::default();
        let mut runner = EngineRunner::new(config.session).expect("valid session config");

        let onset = feed(&mut runner, 0.95, config.session.onset_voiced_frames);
        assert!(onset.is_empty(), "onset emits no actions");
        let actions = feed(&mut runner, 0.0, 9);

        assert!(
            matches!(
                actions.as_slice(),
                [(9, SessionAction::TranscribeUtterance { .. })]
            ),
            "got {actions:?}"
        );
    }

    #[test]
    fn smoke_turn_returns_idle() {
        let final_state = run_smoke_turn().expect("smoke turn must succeed");
        assert_eq!(final_state, SessionState::Idle, "smoke turn ends in Idle");
    }
}
