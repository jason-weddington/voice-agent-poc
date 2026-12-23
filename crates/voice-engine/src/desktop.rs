//! Startable, stoppable live session API for in-process callers such as the desktop shell and CLI.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use scriber_core::level::Meter;
use voice_core::ports::{AudioChunk, Clock, LlmClient, PortError, TranscriberPort, VadPort};
use voice_core::{Language, SessionState, TurnId};

use crate::MonotonicClock;
use crate::audio::{CpalDuplexAudio, DuplexAudioConfig};
use crate::cancel::ActiveTurnCancel;
use crate::engine::{
    AudioCaptureHalf, AudioPlaybackHalf, EnginePorts, EngineSummary, VoiceEngine,
    VoiceEngineConfig, VoiceEngineHandle,
};
use crate::llm::{
    McpConnectReport, ProductionLlmClient, ProductionLlmConfig, require_translation_pair,
    write_llm_startup_diagnostics,
};
use crate::session_log::{RecordingCaptureHalf, SessionLog, SessionLogObserver, SessionMetadata};
use crate::speech::models::recognizer_spec;
use crate::speech::{
    PARAKEET_MODEL, SileroVad, SpeechTranscriber, ensure_artifact, ensure_silero_vad,
    recognizer_download_size, recognizer_for,
};
use crate::telemetry::{HeardPhrase, HeardWord, TelemetryObserver, TurnReport};
use crate::tts::MlxTtsConfig;

/// Audio stream source for normalized level callbacks emitted by [`LiveObserver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioLevelSource {
    /// Post-AEC microphone capture stream.
    Mic,
    /// Synthesized speaker playback stream.
    Speaker,
}

/// Thread-safe callback interface receiving live session state transitions, turn reports,
/// and normalized audio levels (`0.0..=1.0`, metered by `scriber_core::level::Meter` at <= 20 Hz).
pub trait LiveObserver: Send + Sync + 'static {
    /// Called once before the engine loop for a session that attempted MCP connections.
    fn on_mcp_reports(&self, _reports: &[McpConnectReport]) {}

    /// Called on every accepted [`SessionState`] transition.
    fn on_transition(&self, _previous: SessionState, _next: SessionState, _timestamp_ms: u64) {}

    /// Called when a conversational turn concludes with its structured [`TurnReport`].
    fn on_turn_report(&self, _report: &TurnReport) {}

    /// Called when the first audio sample of a phrase reaches the output device, so that an app
    /// can show captions.
    ///
    /// The text is as written by the language model, before pronunciation rewrites. Everything
    /// the voice says is reported, including what it says while waiting for a tool. A phrase cut
    /// off (interrupted or cancelled) before it is heard is not reported. Clear captions from
    /// [`Self::on_transition`]. This runs on the engine's coordinator thread: return quickly.
    fn on_phrase_heard(&self, _phrase: &HeardPhrase) {}

    /// Called as playback reaches a timed word in the current phrase.
    fn on_word_heard(&self, _word: &HeardWord) {}

    /// Called with a normalized `0.0..=1.0` audio level tagged with its [`AudioLevelSource`].
    fn on_audio_level(&self, _source: AudioLevelSource, _level: f32) {}
}

/// Cloneable cross-thread stop handle for a running [`LiveSession`].
#[derive(Debug, Clone)]
pub struct LiveStopper {
    cancel: ActiveTurnCancel,
    shutdown: Arc<AtomicBool>,
}

impl LiveStopper {
    /// Signals all pipeline threads to stop at their next check without waiting for join.
    ///
    /// Sets the `VoiceEngineHandle` shutdown flag with `Ordering::Release` and clears
    /// [`ActiveTurnCancel`], matching `VoiceEngineHandle::stop`.
    pub fn stop(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.cancel.clear();
    }
}

/// Handle to a running live [`VoiceEngine`] session spawned by [`start_live`].
///
/// This handle does not retain a clone of the caller's [`LiveObserver`], so once the pipeline
/// worker threads exit the observer is dropped even before [`LiveSession::join`] is called.
#[derive(Debug)]
pub struct LiveSession {
    handle: VoiceEngineHandle,
    stopper: LiveStopper,
}

impl LiveSession {
    fn from_handle(handle: VoiceEngineHandle) -> Self {
        let stopper = LiveStopper {
            cancel: handle.cancel_token(),
            shutdown: handle.shutdown_flag(),
        };
        Self { handle, stopper }
    }

    /// Speaks the supplied text through the live playback pipeline.
    ///
    /// Returns whether the coordinator accepted the turn.
    ///
    /// # Errors
    ///
    /// Returns `Failed` for blank text or a call from this session’s observer callback,
    /// and `Unavailable` if the session has stopped.
    pub fn say(&self, text: impl Into<String>) -> Result<bool, PortError> {
        self.handle.say(text)
    }

    /// Submits the supplied text as the next user turn.
    ///
    /// Returns whether the coordinator accepted the turn.
    ///
    /// # Errors
    ///
    /// Returns `Failed` for blank text or a call from this session’s observer callback,
    /// and `Unavailable` if the session has stopped.
    pub fn submit_text(&self, text: impl Into<String>) -> Result<bool, PortError> {
        self.handle.submit_text(text)
    }

    /// Returns a cloneable [`LiveStopper`] usable from another thread while blocked in [`Self::join`].
    #[must_use]
    pub fn stopper(&self) -> LiveStopper {
        self.stopper.clone()
    }

    /// Requests pipeline shutdown without waiting for worker threads to exit.
    pub fn stop(&self) {
        self.stopper.stop();
    }

    /// Waits for the coordinator and all worker threads to finish, returning [`EngineSummary`].
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if a thread panicked or the coordinator exited with an error.
    pub fn join(self) -> Result<EngineSummary, PortError> {
        self.handle.join()
    }
}

/// Everything a live session needs, already resolved.
///
/// An embedding application builds this from its own settings and passes it to [`start_live`].
/// The `voice-cli` and desktop shell build it from their flags with [`crate::build_live_config`].
#[derive(Debug, Clone)]
pub struct LiveConfig {
    /// Turn-taking, queueing, turn limit and pronunciation settings for [`VoiceEngine`].
    /// [`VoiceEngineConfig::with_end_of_turn_pause_ms`] sets how long a pause ends a turn.
    pub engine: VoiceEngineConfig,
    /// The language model backend and its settings, including the system prompt. An explicit
    /// Talos `store_path` is kept; when it is `None` the session uses `talos.db` in its log
    /// folder, or stays in memory if there is no log.
    pub llm: ProductionLlmConfig,
    /// Speech synthesis model and voice.
    pub tts: MlxTtsConfig,
    /// The language the person speaks. It picks the speech recognizer (see
    /// [`crate::recognizer_for`]).
    pub input_language: Language,
    /// A second language the person may speak in the same session. It must differ from
    /// `input_language` and cannot be used with translation. With one, Qwen3-ASR recognizes both
    /// and detects which it hears, so each turn is transcribed in the language it was spoken in.
    pub second_input_language: Option<Language>,
    /// The main speech synthesis language and the target for translation.
    /// With two input languages, speech synthesis can select a language per clause
    /// (see [`Language::for_text`]).
    pub output_language: Language,
    /// Set to true for the standard reply-language instruction in multilingual sessions.
    /// Set to false to let the application's system prompt decide the reply language.
    /// Translation always uses [`Self::output_language`].
    pub enforce_reply_language: bool,
    /// Terms that bias speech recognition.
    pub asr_vocabulary: Vec<String>,
    /// Folder holding the Silero VAD and speech recognizer model files. The Silero VAD file is
    /// written here from the program and a missing Parakeet file is downloaded; [`start_live`] never
    /// downloads Qwen3-ASR, so fetch it first with [`crate::download_recognizer`].
    pub model_dir: PathBuf,
    /// Base folder for session logs (`events.jsonl` and `mic.wav`), or `None` to keep no log.
    pub session_log_dir: Option<PathBuf>,
    /// Optional local forced-aligner model folder for word timing.
    pub aligner_model_dir: Option<PathBuf>,
}

impl LiveConfig {
    /// Validates the engine, language model and speech settings, that a second input language
    /// differs from the first and is not combined with translation, and that translation is
    /// between two different languages.
    pub(crate) fn validate(&self) -> Result<(), PortError> {
        self.engine.validate()?;
        self.llm.validate()?;
        self.tts.validate()?;
        if self
            .aligner_model_dir
            .as_ref()
            .is_some_and(|path| path.as_os_str().is_empty())
        {
            return Err(PortError::Failed(
                "aligner_model_dir must not be empty".to_owned(),
            ));
        }
        if let Some(second) = self.second_input_language {
            if matches!(self.llm, ProductionLlmConfig::Translation(_)) {
                return Err(PortError::Failed(
                    "translation needs one input language: remove the second input language"
                        .to_owned(),
                ));
            }
            if second == self.input_language {
                return Err(PortError::Failed(
                    "the second input language must differ from the input language".to_owned(),
                ));
            }
        }
        if matches!(self.llm, ProductionLlmConfig::Translation(_)) {
            require_translation_pair(self.input_language, self.output_language)?;
        }
        Ok(())
    }
}

/// Opens the optional session log, loads the models, opens default CPAL duplex audio, then starts a
/// live [`VoiceEngine`] session and returns a [`LiveSession`] without blocking until the
/// conversation ends.
///
/// # Errors
///
/// Returns [`PortError::Unavailable`] if `input_language`, or any pair with
/// `second_input_language`, needs Qwen3-ASR and it is not installed in `model_dir`, and
/// [`PortError`] if config validation (including a second input language that equals the first or
/// is combined with translation), session log creation, model/port initialization,
/// audio device opening, or engine thread spawning fails.
///
/// # Examples
///
/// ```no_run
/// use std::path::PathBuf;
/// use std::sync::Arc;
///
/// use voice_engine::{
///     LiveConfig, LiveObserver, MlxTtsConfig, OllamaConfig, ProductionLlmConfig,
///     VoiceEngineConfig, start_live,
/// };
///
/// struct Observer;
/// impl LiveObserver for Observer {}
///
/// let config = LiveConfig {
///     engine: VoiceEngineConfig::default(),
///     llm: ProductionLlmConfig::Ollama(OllamaConfig::default()),
///     tts: MlxTtsConfig::default(),
///     input_language: Default::default(),
///     second_input_language: None,
///     output_language: Default::default(),
///     enforce_reply_language: true,
///     asr_vocabulary: Vec::new(),
///     model_dir: PathBuf::from("/path/to/models"),
///     session_log_dir: None,
///     aligner_model_dir: None,
/// };
/// let session = start_live(config, Arc::new(Observer))?;
/// session.join()?;
/// # Ok::<(), voice_core::ports::PortError>(())
/// ```
///
/// The agent replies in another language when `output_language` says so.
///
/// ```no_run
/// # use std::path::PathBuf;
/// # use std::sync::Arc;
/// use voice_core::Language;
/// use voice_engine::{
///     LiveConfig, LiveObserver, MlxTtsConfig, OllamaConfig, ProductionLlmConfig,
///     VoiceEngineConfig, start_live,
/// };
/// # struct Observer;
/// # impl LiveObserver for Observer {}
///
/// let config = LiveConfig {
///     engine: VoiceEngineConfig::default(),
///     llm: ProductionLlmConfig::Ollama(OllamaConfig::default()),
///     tts: MlxTtsConfig::default(),
///     input_language: Language::English,
///     second_input_language: None,
///     output_language: Language::Japanese,
///     enforce_reply_language: true,
///     asr_vocabulary: Vec::new(),
///     model_dir: PathBuf::from("/path/to/models"),
///     session_log_dir: None,
///     aligner_model_dir: None,
/// };
/// start_live(config, Arc::new(Observer))?.join()?;
/// # Ok::<(), voice_core::ports::PortError>(())
/// ```
///
/// Translation speaks what the user said in `input_language` in `output_language` instead of
/// answering it.
///
/// ```no_run
/// # use std::path::PathBuf;
/// # use std::sync::Arc;
/// use voice_core::Language;
/// use voice_engine::{
///     LiveConfig, LiveObserver, MlxTtsConfig, ProductionLlmConfig, TranslationConfig,
///     VoiceEngineConfig, start_live,
/// };
/// # struct Observer;
/// # impl LiveObserver for Observer {}
///
/// let config = LiveConfig {
///     engine: VoiceEngineConfig::default(),
///     llm: ProductionLlmConfig::Translation(TranslationConfig::default()),
///     tts: MlxTtsConfig::default(),
///     input_language: Language::English,
///     second_input_language: None,
///     output_language: Language::Japanese,
///     enforce_reply_language: true,
///     asr_vocabulary: Vec::new(),
///     model_dir: PathBuf::from("/path/to/models"),
///     session_log_dir: None,
///     aligner_model_dir: None,
/// };
/// start_live(config, Arc::new(Observer))?.join()?;
/// # Ok::<(), voice_core::ports::PortError>(())
/// ```
pub fn start_live<O: LiveObserver>(
    config: LiveConfig,
    observer: Arc<O>,
) -> Result<LiveSession, PortError> {
    config.validate()?;
    start_live_with_configs(config, observer, None, RecognizerDownload::ParakeetOnly)
}

pub(crate) fn open_live_session_log(
    log_dir: &Path,
    config: &LiveConfig,
    stderr: Option<&mut dyn Write>,
) -> Result<SessionLog, PortError> {
    let session_log = SessionLog::create(
        log_dir,
        SessionMetadata {
            ollama_model: config.llm.model().to_owned(),
            tts_model: config.tts.model.clone(),
            tts_voice: config.tts.voice.clone().unwrap_or_default(),
            sample_rate_hz: config.engine.session.sample_rate_hz,
        },
    )?;
    if let Some(err_writer) = stderr {
        writeln!(err_writer, "session_log={}", session_log.dir().display())
            .and_then(|()| err_writer.flush())
            .map_err(|err| {
                PortError::Failed(format!("failed to write session log path to stderr: {err}"))
            })?;
    }
    Ok(session_log)
}

/// Which missing speech recognizers starting a session may download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecognizerDownload {
    /// Only Parakeet, so an application is never surprised by the Qwen3-ASR download.
    ParakeetOnly,
    /// Whichever the input language needs.
    Any,
}

/// Refuses a session whose recognizer is missing and may not be downloaded, without creating
/// anything. Returns the recognizer file if this had to verify it, so it is not hashed twice.
fn require_recognizer(
    model_dir: &Path,
    language: Language,
    second_language: Option<Language>,
    download: RecognizerDownload,
) -> Result<Option<PathBuf>, PortError> {
    if download == RecognizerDownload::Any
        || recognizer_for(language, second_language) == PARAKEET_MODEL
    {
        return Ok(None);
    }
    if recognizer_download_size(model_dir, language, second_language).is_some() {
        let languages = second_language.map_or_else(
            || language.to_string(),
            |second| format!("{language} and {second}"),
        );
        return Err(PortError::Unavailable(format!(
            "the {languages} speech recognizer is not installed in `{}`: call \
             download_recognizer first",
            model_dir.display()
        )));
    }
    let spec = recognizer_spec(language, second_language);
    Ok(Some(model_dir.join(spec.filename)))
}

/// Returns the verified recognizer file for the session's input languages, downloading it if it is missing.
pub(crate) fn ensure_recognizer(
    model_dir: &Path,
    language: Language,
    second_language: Option<Language>,
) -> Result<PathBuf, PortError> {
    let spec = recognizer_spec(language, second_language);
    let (path, _) = ensure_artifact(model_dir, &spec, &|_| {})?;
    Ok(path)
}

pub(crate) fn start_live_with_configs<O: LiveObserver>(
    mut config: LiveConfig,
    observer: Arc<O>,
    mut stderr: Option<&mut dyn Write>,
    download: RecognizerDownload,
) -> Result<LiveSession, PortError> {
    let installed = require_recognizer(
        &config.model_dir,
        config.input_language,
        config.second_input_language,
        download,
    )?;
    let mut session_log = match config.session_log_dir.as_deref() {
        None => None,
        Some(log_dir) => {
            let log_stderr: Option<&mut dyn Write> = match stderr {
                Some(ref mut writer) => Some(&mut **writer),
                None => None,
            };
            Some(open_live_session_log(log_dir, &config, log_stderr)?)
        }
    };
    if let ProductionLlmConfig::Talos(ref mut talos_cfg) = config.llm {
        talos_cfg.store_path = resolve_talos_store_path(
            talos_cfg.store_path.as_deref(),
            session_log.as_ref().map(SessionLog::dir),
        );
    }
    let (ports, audio) = prepare_before_capture(
        || {
            let asr_path = match installed {
                Some(path) => path,
                None => ensure_recognizer(
                    &config.model_dir,
                    config.input_language,
                    config.second_input_language,
                )?,
            };
            let ports = prepare_production_ports(
                &config.model_dir,
                &asr_path,
                config.llm,
                config.tts,
                (config.input_language, config.second_input_language),
                config.output_language,
                config.enforce_reply_language,
                &config.asr_vocabulary,
                config.aligner_model_dir,
            )?;
            publish_mcp_reports(
                ports.llm.mcp_reports(),
                session_log.as_mut(),
                observer.as_ref(),
            )?;
            if let Some(err_writer) = stderr {
                write_llm_startup_diagnostics(err_writer, &ports.llm)?;
            }
            Ok(ports)
        },
        || CpalDuplexAudio::open_default(DuplexAudioConfig::default()),
    )?;
    let (capture, playback) = audio.split();
    spawn_live_session(
        config.engine,
        capture,
        playback,
        ports,
        MonotonicClock::new(),
        session_log,
        observer,
    )
}

fn publish_mcp_reports(
    reports: &[McpConnectReport],
    session_log: Option<&mut SessionLog>,
    observer: &dyn LiveObserver,
) -> Result<(), PortError> {
    if !reports.is_empty() {
        if let Some(log) = session_log {
            log.write_mcp_reports(reports)?;
        }
        observer.on_mcp_reports(reports);
    }
    Ok(())
}

pub(crate) fn resolve_talos_store_path(
    explicit_session_db: Option<&Path>,
    live_session_log_dir: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path) = explicit_session_db {
        return Some(path.to_path_buf());
    }
    live_session_log_dir.map(|dir| dir.join("talos.db"))
}

/// The languages besides the reply language that a clause may be spoken in: both input languages
/// of a session that has two, otherwise none.
fn speech_alternatives(input: Language, second_input: Option<Language>) -> Vec<Language> {
    second_input.map_or_else(Vec::new, |second| vec![input, second])
}

#[cfg(target_os = "macos")]
fn prepare_tts(
    config: MlxTtsConfig,
    language: Language,
    alternatives: Vec<Language>,
    aligner_model_dir: Option<PathBuf>,
) -> Result<crate::engine::PreparedTts, PortError> {
    crate::engine::spawn_tts_worker_with_aligner((language, alternatives.clone()), move || {
        let aligner = aligner_model_dir
            .as_deref()
            .map(crate::align::NativeWordAligner::load)
            .transpose()?;
        let tts = crate::tts::NativeQwen3Tts::load(config, language, alternatives)?;
        tts.warm_up()?;
        Ok((
            tts,
            aligner.map(|aligner| -> Box<dyn crate::align::WordAligner> { Box::new(aligner) }),
        ))
    })
}

#[cfg(not(target_os = "macos"))]
fn prepare_tts(
    _config: MlxTtsConfig,
    _language: Language,
    _alternatives: Vec<Language>,
    _aligner_model_dir: Option<PathBuf>,
) -> Result<crate::engine::PreparedTts, PortError> {
    Err(PortError::Failed(
        "native Qwen3 TTS requires macOS".to_owned(),
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "startup takes independent model and session settings"
)]
pub(crate) fn prepare_production_ports(
    model_dir: &Path,
    asr_path: &Path,
    llm_cfg: ProductionLlmConfig,
    tts_cfg: MlxTtsConfig,
    (input_language, second_input_language): (Language, Option<Language>),
    output_language: Language,
    enforce_reply_language: bool,
    asr_vocabulary: &[String],
    aligner_model_dir: Option<PathBuf>,
) -> Result<
    EnginePorts<SileroVad, SpeechTranscriber, ProductionLlmClient, crate::engine::PreparedTts>,
    PortError,
> {
    let vad_path = ensure_silero_vad(model_dir)?;

    let vad = SileroVad::load(vad_path)?;
    let transcriber =
        SpeechTranscriber::load_warmed(asr_path, input_language, second_input_language, None)?
            .with_vocabulary(asr_vocabulary);

    let mut llm = ProductionLlmClient::from_config(
        llm_cfg,
        input_language,
        second_input_language,
        output_language,
        enforce_reply_language,
    )?;
    llm.warm_up()?;

    let alternatives = speech_alternatives(input_language, second_input_language);
    let tts = prepare_tts(tts_cfg, output_language, alternatives, aligner_model_dir)?;

    Ok(EnginePorts {
        vad,
        transcriber,
        llm,
        tts,
    })
}

fn prepare_before_capture<P, A>(
    prepare: impl FnOnce() -> Result<P, PortError>,
    open: impl FnOnce() -> Result<A, PortError>,
) -> Result<(P, A), PortError> {
    let ports = prepare()?;
    let audio = open()?;
    Ok((ports, audio))
}

fn meter_reading_to_f32(reading: f64) -> f32 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "scriber_core::level::Meter returns a reading clamped to 0.0..=1.0"
    )]
    #[expect(
        clippy::as_conversions,
        reason = "narrowing clamped 0.0..=1.0 f64 meter reading to f32"
    )]
    let level = reading as f32;
    level
}

struct LiveTelemetryObserver<O> {
    observer: Arc<O>,
}

impl<O: LiveObserver> TelemetryObserver for LiveTelemetryObserver<O> {
    fn on_turn_report(&mut self, report: &TurnReport) {
        self.observer.on_turn_report(report);
    }

    fn on_transition(&mut self, previous: SessionState, next: SessionState, timestamp_ms: u64) {
        self.observer.on_transition(previous, next, timestamp_ms);
    }

    fn on_phrase_heard(&mut self, phrase: &HeardPhrase) {
        self.observer.on_phrase_heard(phrase);
    }

    fn on_word_heard(&mut self, word: &HeardWord) {
        self.observer.on_word_heard(word);
    }
}

struct MeteringCaptureHalf<C, O> {
    inner: C,
    meter: Meter,
    meter_sample_rate_hz: u32,
    observer: Arc<O>,
}

impl<C: AudioCaptureHalf, O: LiveObserver> MeteringCaptureHalf<C, O> {
    fn new(inner: C, observer: Arc<O>) -> Self {
        let sample_rate_hz = inner.capture_sample_rate_hz();
        Self {
            inner,
            meter: Meter::new(1, sample_rate_hz),
            meter_sample_rate_hz: sample_rate_hz,
            observer,
        }
    }
}

impl<C: AudioCaptureHalf, O: LiveObserver> AudioCaptureHalf for MeteringCaptureHalf<C, O> {
    fn capture_sample_rate_hz(&self) -> u32 {
        self.inner.capture_sample_rate_hz()
    }

    fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError> {
        let maybe_chunk = self.inner.read_capture()?;
        if let Some(ref chunk) = maybe_chunk
            && !chunk.pcm.is_empty()
        {
            if chunk.sample_rate_hz != self.meter_sample_rate_hz {
                self.meter = Meter::new(1, chunk.sample_rate_hz);
                self.meter_sample_rate_hz = chunk.sample_rate_hz;
            }
            if let Some(reading) = self.meter.feed(&chunk.pcm) {
                self.observer
                    .on_audio_level(AudioLevelSource::Mic, meter_reading_to_f32(reading));
            }
        }
        Ok(maybe_chunk)
    }

    fn flush_playback(&mut self, turn_id: TurnId) -> Result<(), PortError> {
        self.inner.flush_playback(turn_id)
    }

    fn set_playback_ducked(&mut self, ducked: bool) {
        self.inner.set_playback_ducked(ducked);
    }

    fn last_rendered_turn_id(&self) -> Option<TurnId> {
        self.inner.last_rendered_turn_id()
    }

    fn consumed_samples(&self) -> Option<u64> {
        self.inner.consumed_samples()
    }

    fn is_capture_eof(&self) -> bool {
        self.inner.is_capture_eof()
    }
}

struct MeteringPlaybackHalf<P, O> {
    inner: P,
    meter: Meter,
    meter_sample_rate_hz: u32,
    observer: Arc<O>,
}

impl<P: AudioPlaybackHalf, O: LiveObserver> MeteringPlaybackHalf<P, O> {
    fn new(inner: P, observer: Arc<O>) -> Self {
        let sample_rate_hz = inner.playback_sample_rate_hz();
        Self {
            inner,
            meter: Meter::new(1, sample_rate_hz),
            meter_sample_rate_hz: sample_rate_hz,
            observer,
        }
    }
}

impl<P: AudioPlaybackHalf, O: LiveObserver> AudioPlaybackHalf for MeteringPlaybackHalf<P, O> {
    fn playback_channels(&self) -> u16 {
        self.inner.playback_channels()
    }

    fn playback_sample_rate_hz(&self) -> u32 {
        self.inner.playback_sample_rate_hz()
    }

    fn write_playback_slice(
        &mut self,
        turn_id: TurnId,
        chunk: &AudioChunk,
        max_wait: Duration,
    ) -> Result<bool, PortError> {
        let sync_dac = self.inner.write_playback_slice(turn_id, chunk, max_wait)?;
        if !chunk.pcm.is_empty() {
            if chunk.sample_rate_hz != self.meter_sample_rate_hz {
                self.meter = Meter::new(1, chunk.sample_rate_hz);
                self.meter_sample_rate_hz = chunk.sample_rate_hz;
            }
            if let Some(reading) = self.meter.feed(&chunk.pcm) {
                self.observer
                    .on_audio_level(AudioLevelSource::Speaker, meter_reading_to_f32(reading));
            }
        }
        Ok(sync_dac)
    }

    fn enqueued_samples(&self) -> Option<u64> {
        self.inner.enqueued_samples()
    }
}

fn spawn_live_session<C, P, V, A, L, T, K, O>(
    engine_cfg: VoiceEngineConfig,
    capture: C,
    playback: P,
    ports: EnginePorts<V, A, L, T>,
    clock: K,
    session_log: Option<SessionLog>,
    observer: Arc<O>,
) -> Result<LiveSession, PortError>
where
    C: AudioCaptureHalf,
    P: AudioPlaybackHalf,
    V: VadPort + Send + 'static,
    A: TranscriberPort + Send + 'static,
    L: LlmClient + Send + 'static,
    T: crate::engine::TtsWorkerSource,
    K: Clock + Send + 'static,
    O: LiveObserver,
{
    let metering_capture = MeteringCaptureHalf::new(capture, Arc::clone(&observer));
    let metering_playback = MeteringPlaybackHalf::new(playback, Arc::clone(&observer));
    let telemetry_observer = LiveTelemetryObserver { observer };

    let handle = if let Some(log) = session_log {
        let (events_writer, wav_writer) = log.into_parts();
        let recording_capture = RecordingCaptureHalf::new(metering_capture, wav_writer);
        let logging_observer = SessionLogObserver::new(events_writer, telemetry_observer);
        VoiceEngine::spawn_split(
            engine_cfg,
            recording_capture,
            metering_playback,
            ports,
            clock,
            logging_observer,
        )?
    } else {
        VoiceEngine::spawn_split(
            engine_cfg,
            metering_capture,
            metering_playback,
            ports,
            clock,
            telemetry_observer,
        )?
    };

    Ok(LiveSession::from_handle(handle))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::fs;
    use std::sync::mpsc::RecvTimeoutError;
    use std::sync::{Barrier, Mutex, mpsc};
    use std::thread;
    use voice_core::ports::TtsEngine;

    use tempfile::tempdir;
    use voice_core::ports::{CancelCheck, VadFrames, VadInfo};
    use voice_core::{
        ChatMessage, ClauseSplitterConfig, ResponderEvent, SessionConfig, TurnOutcome, TurnTimings,
    };

    use super::*;
    use crate::llm::{OllamaConfig, TalosConfig, TranslationConfig};
    use crate::replay::decode_wav_to_16khz_mono;
    use crate::session_log::SessionLogRecord;
    use crate::telemetry::TurnReportOutcome;

    fn test_live_config(session_log_dir: Option<PathBuf>) -> LiveConfig {
        LiveConfig {
            engine: VoiceEngineConfig::default(),
            llm: ProductionLlmConfig::Ollama(OllamaConfig::default()),
            tts: MlxTtsConfig::default(),
            input_language: Language::English,
            second_input_language: None,
            output_language: Language::English,
            enforce_reply_language: true,
            asr_vocabulary: Vec::new(),
            model_dir: PathBuf::from("unused-models"),
            session_log_dir,
            aligner_model_dir: None,
        }
    }

    #[test]
    fn live_config_rejects_an_empty_aligner_model_path() {
        let mut config = test_live_config(None);
        config.aligner_model_dir = Some(PathBuf::new());
        assert!(matches!(
            config.validate(),
            Err(PortError::Failed(message)) if message.contains("aligner_model_dir")
        ));
    }

    #[test]
    fn start_live_rejects_invalid_configs_before_creating_a_session_log() {
        let dir = tempdir().expect("create tempdir");
        let log_dir = dir.path().join("sessions");
        let valid = test_live_config(Some(log_dir.clone()));

        let mut bad_engine = valid.clone();
        bad_engine.engine.playback_slice_ms = 0;
        let mut bad_llm = valid.clone();
        bad_llm.llm = ProductionLlmConfig::Talos(Box::new(TalosConfig {
            model: String::new(),
            ..TalosConfig::default()
        }));
        let mut bad_tts = valid;
        bad_tts.tts.model = String::new();

        let errors = [
            bad_engine.engine.validate(),
            bad_llm.llm.validate(),
            bad_tts.tts.validate(),
        ];
        for (config, expected) in [bad_engine, bad_llm, bad_tts].into_iter().zip(errors) {
            let err = start_live(config, Arc::new(DefaultNoopObserver))
                .expect_err("invalid config must fail");
            assert_eq!(
                Err(err),
                expected,
                "start_live returns the validate() error"
            );
            assert!(!log_dir.exists(), "nothing is created in session_log_dir");
        }
    }

    #[test]
    fn start_live_rejects_translation_into_the_input_language_before_creating_anything() {
        let dir = tempdir().expect("create tempdir");
        let log_dir = dir.path().join("sessions");
        let model_dir = dir.path().join("models");
        let mut config = test_live_config(Some(log_dir.clone()));
        config.model_dir = model_dir.clone();
        config.llm = ProductionLlmConfig::Translation(TranslationConfig::default());

        let err = start_live(config, Arc::new(DefaultNoopObserver))
            .expect_err("translation into the input language must fail");
        assert_eq!(
            err,
            PortError::Failed(
                "translation needs an output language different from the input language".to_owned()
            )
        );
        assert!(!log_dir.exists(), "no session log folder");
        assert!(!model_dir.exists(), "no model folder");
    }

    #[test]
    fn translation_from_japanese_into_english_is_valid() {
        let mut config = test_live_config(None);
        config.llm = ProductionLlmConfig::Translation(TranslationConfig::default());
        config.input_language = Language::Japanese;
        assert_eq!(config.validate(), Ok(()));
        config.output_language = Language::Japanese;
        assert!(config.validate().is_err());
    }

    #[test]
    fn start_live_without_the_japanese_recognizer_creates_nothing() {
        let dir = tempdir().expect("create tempdir");
        let log_dir = dir.path().join("sessions");
        let model_dir = dir.path().join("models");
        let mut config = test_live_config(Some(log_dir.clone()));
        config.model_dir = model_dir.clone();
        config.input_language = Language::Japanese;

        let err = start_live(config, Arc::new(DefaultNoopObserver))
            .expect_err("the recognizer is not installed");
        assert!(
            matches!(&err, PortError::Unavailable(message)
                if message.contains("Japanese") && message.contains("download_recognizer")),
            "{err:?}"
        );
        assert!(!log_dir.exists(), "no session log folder");
        assert!(!model_dir.exists(), "no model folder");
    }

    #[test]
    fn start_live_without_the_recognizer_for_two_languages_creates_nothing() {
        let dir = tempdir().expect("create tempdir");
        let log_dir = dir.path().join("sessions");
        let model_dir = dir.path().join("models");
        let mut config = test_live_config(Some(log_dir.clone()));
        config.model_dir = model_dir.clone();
        config.second_input_language = Some(Language::Spanish);

        let err = start_live(config, Arc::new(DefaultNoopObserver))
            .expect_err("the recognizer is not installed");
        assert!(
            matches!(&err, PortError::Unavailable(message)
                if message.contains("English and Spanish")
                    && message.contains("download_recognizer")),
            "{err:?}"
        );
        assert!(!log_dir.exists(), "no session log folder");
        assert!(!model_dir.exists(), "no model folder");
    }

    #[test]
    fn start_live_refuses_a_second_language_it_cannot_use_before_creating_anything() {
        let dir = tempdir().expect("create tempdir");
        let log_dir = dir.path().join("sessions");
        let model_dir = dir.path().join("models");
        let mut translating = test_live_config(Some(log_dir.clone()));
        translating.model_dir = model_dir.clone();
        let mut repeated = translating.clone();
        translating.llm = ProductionLlmConfig::Translation(TranslationConfig::default());
        translating.output_language = Language::German;
        translating.second_input_language = Some(Language::Japanese);
        repeated.second_input_language = Some(Language::English);

        for (config, reason) in [
            (
                translating,
                "translation needs one input language: remove the second input language",
            ),
            (
                repeated,
                "the second input language must differ from the input language",
            ),
        ] {
            let err = start_live(config, Arc::new(DefaultNoopObserver))
                .expect_err("the second language must be refused");
            assert_eq!(err, PortError::Failed(reason.to_owned()));
            assert!(!log_dir.exists(), "no session log folder");
            assert!(!model_dir.exists(), "no model folder");
        }
    }

    #[test]
    fn mixed_reply_uses_both_speech_languages_when_the_app_chooses() {
        let config = LiveConfig {
            input_language: Language::English,
            second_input_language: Some(Language::Japanese),
            output_language: Language::English,
            enforce_reply_language: false,
            ..test_live_config(None)
        };
        let alternatives = speech_alternatives(config.input_language, config.second_input_language);
        let mut splitter = voice_core::ClauseSplitter::new(ClauseSplitterConfig::default())
            .expect("default clause config");
        let clauses = splitter.push("Can you tell me where the station is? 駅はどこですか。");
        let languages: Vec<_> = clauses
            .into_iter()
            .chain(splitter.finish())
            .map(|clause| config.output_language.for_text(&clause.text, &alternatives))
            .collect();
        assert_eq!(languages, [Language::English, Language::Japanese]);
    }

    #[test]
    fn speech_alternatives_are_both_input_languages_only_when_there_are_two() {
        assert_eq!(speech_alternatives(Language::English, None), []);
        assert_eq!(
            speech_alternatives(Language::Japanese, Some(Language::English)),
            [Language::Japanese, Language::English]
        );
    }

    #[test]
    fn session_start_records_the_llm_config_model() {
        let talos = ProductionLlmConfig::Talos(Box::new(TalosConfig {
            model: "talos-model".to_owned(),
            ..TalosConfig::default()
        }));
        let ollama = ProductionLlmConfig::Ollama(OllamaConfig {
            model: "ollama-model".to_owned(),
            ..OllamaConfig::default()
        });
        for (llm, expected) in [(talos, "talos-model"), (ollama, "ollama-model")] {
            let dir = tempdir().expect("create tempdir");
            let mut config = test_live_config(Some(dir.path().to_path_buf()));
            config.llm = llm;
            let session_log =
                open_live_session_log(dir.path(), &config, None).expect("open live session log");
            let events_path = session_log.events_path().to_path_buf();
            drop(session_log.into_parts());

            let events_raw = fs::read_to_string(events_path).expect("read events.jsonl");
            let first = events_raw.lines().next().expect("session_start line");
            let record: serde_json::Value = serde_json::from_str(first).expect("parse line");
            assert_eq!(
                record
                    .get("ollama_model")
                    .and_then(serde_json::Value::as_str),
                Some(expected),
                "session_start takes ollama_model from the LLM config: {first}"
            );
        }
    }

    #[test]
    fn live_capture_waits_for_tts_readiness() {
        let (warming, entered) = mpsc::sync_channel(0);
        let (resume, resume_rx) = mpsc::channel();
        let (opening, opened) = mpsc::channel();
        let startup = thread::spawn(move || {
            prepare_before_capture(
                || {
                    crate::engine::spawn_tts_worker(move || {
                        warming.send(()).expect("observe warmup start");
                        resume_rx.recv().expect("finish warmup");
                        Ok(test_ports().tts)
                    })
                },
                || {
                    opening
                        .send(())
                        .map_err(|err| PortError::Failed(err.to_string()))
                },
            )
        });
        entered
            .recv_timeout(Duration::from_secs(2))
            .expect("warming");
        assert_eq!(opened.try_recv(), Err(mpsc::TryRecvError::Empty));
        resume.send(()).expect("resume warmup");
        opened
            .recv_timeout(Duration::from_secs(2))
            .expect("open capture");
        drop(startup.join().expect("startup thread").expect("start"));
    }

    #[test]
    fn live_capture_stays_closed_on_tts_warmup_failure() {
        let result = prepare_before_capture(
            || {
                crate::engine::spawn_tts_worker::<StaticTts>(|| {
                    Err(PortError::Failed("warmup failed".to_owned()))
                })
            },
            || -> Result<(), PortError> { panic!("opened capture after warmup failed") },
        );
        assert!(matches!(result, Err(PortError::Failed(message)) if message == "warmup failed"));
    }

    #[test]
    fn audio_open_failure_releases_ready_tts() {
        struct DropTts(StaticTts, mpsc::Sender<()>);
        impl Drop for DropTts {
            fn drop(&mut self) {
                self.1.send(()).expect("observe TTS drop");
            }
        }
        impl TtsEngine for DropTts {
            fn synthesize_clause(
                &mut self,
                turn: TurnId,
                text: &str,
                cancel: &dyn CancelCheck,
                on_chunk: &mut dyn FnMut(AudioChunk),
            ) -> Result<(), PortError> {
                self.0.synthesize_clause(turn, text, cancel, on_chunk)
            }
        }

        let (dropped, dropped_rx) = mpsc::channel();
        let result = prepare_before_capture(
            || crate::engine::spawn_tts_worker(move || Ok(DropTts(test_ports().tts, dropped))),
            || Err::<(), _>(PortError::Failed("audio open failed".to_owned())),
        );
        assert!(
            matches!(result, Err(PortError::Failed(message)) if message == "audio open failed")
        );
        dropped_rx
            .try_recv()
            .expect("ready TTS was dropped before returning");
    }

    fn assert_send<T: Send>() {}
    fn assert_clone_send_sync<T: Clone + Send + Sync>() {}
    fn assert_live_observer_bounds<T: LiveObserver + Send + Sync + 'static>() {}

    #[derive(Default)]
    struct DefaultNoopObserver;

    impl LiveObserver for DefaultNoopObserver {}

    #[test]
    fn startup_delivers_only_nonempty_mcp_reports() {
        #[derive(Default)]
        struct StartupObserver(Mutex<Vec<Vec<McpConnectReport>>>);

        impl LiveObserver for StartupObserver {
            fn on_mcp_reports(&self, reports: &[McpConnectReport]) {
                self.0
                    .lock()
                    .expect("startup reports")
                    .push(reports.to_vec());
            }
        }

        let observer = StartupObserver::default();
        let reports = [McpConnectReport::Failed {
            name: "tutor".to_owned(),
            error: "unavailable".to_owned(),
            error_kind: "http_status",
            http_status: Some(405),
            auth: "none",
            connect_ms: 3,
        }];
        publish_mcp_reports(&[], None, &observer).expect("no reports");
        publish_mcp_reports(&reports, None, &observer).expect("deliver reports");
        publish_mcp_reports(&reports, None, &DefaultNoopObserver).expect("optional callback");
        assert_eq!(
            *observer.0.lock().expect("startup reports"),
            [reports.to_vec()]
        );
    }

    #[derive(Default)]
    struct RecordingObserver {
        transitions: Mutex<Vec<(SessionState, SessionState, u64)>>,
        reports: Mutex<Vec<TurnReport>>,
        levels: Mutex<Vec<(AudioLevelSource, f32)>>,
        phrases: Mutex<Vec<HeardPhrase>>,
    }

    impl LiveObserver for RecordingObserver {
        fn on_transition(&self, previous: SessionState, next: SessionState, timestamp_ms: u64) {
            self.transitions.lock().expect("transitions mutex").push((
                previous,
                next,
                timestamp_ms,
            ));
        }

        fn on_turn_report(&self, report: &TurnReport) {
            self.reports
                .lock()
                .expect("reports mutex")
                .push(report.clone());
        }

        fn on_phrase_heard(&self, phrase: &HeardPhrase) {
            self.phrases
                .lock()
                .expect("phrases mutex")
                .push(phrase.clone());
        }

        fn on_audio_level(&self, source: AudioLevelSource, level: f32) {
            self.levels
                .lock()
                .expect("levels mutex")
                .push((source, level));
        }
    }

    struct FakeCaptureHalf {
        sample_rate_hz: u32,
        chunks: VecDeque<AudioChunk>,
        eof_when_empty: bool,
        eof: bool,
        flushed: Vec<TurnId>,
        ducked: Vec<bool>,
        last_rendered: Option<TurnId>,
        consumed: Option<u64>,
    }

    impl FakeCaptureHalf {
        fn new(
            sample_rate_hz: u32,
            chunks: impl IntoIterator<Item = AudioChunk>,
            eof_when_empty: bool,
        ) -> Self {
            Self {
                sample_rate_hz,
                chunks: chunks.into_iter().collect(),
                eof_when_empty,
                eof: false,
                flushed: Vec::new(),
                ducked: Vec::new(),
                last_rendered: None,
                consumed: None,
            }
        }
    }

    impl AudioCaptureHalf for FakeCaptureHalf {
        fn capture_sample_rate_hz(&self) -> u32 {
            self.sample_rate_hz
        }

        fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError> {
            if let Some(chunk) = self.chunks.pop_front() {
                return Ok(Some(chunk));
            }
            if self.eof_when_empty {
                self.eof = true;
            }
            Ok(None)
        }

        fn flush_playback(&mut self, turn_id: TurnId) -> Result<(), PortError> {
            self.flushed.push(turn_id);
            Ok(())
        }

        fn set_playback_ducked(&mut self, ducked: bool) {
            self.ducked.push(ducked);
        }

        fn last_rendered_turn_id(&self) -> Option<TurnId> {
            self.last_rendered
        }

        fn consumed_samples(&self) -> Option<u64> {
            self.consumed
        }

        fn is_capture_eof(&self) -> bool {
            self.eof
        }
    }

    struct FakePlaybackHalf {
        sample_rate_hz: u32,
        written: Vec<(TurnId, AudioChunk, Duration)>,
        sync_dac: bool,
        enqueued: Option<u64>,
    }

    impl FakePlaybackHalf {
        fn new(sample_rate_hz: u32, sync_dac: bool, enqueued: Option<u64>) -> Self {
            Self {
                sample_rate_hz,
                written: Vec::new(),
                sync_dac,
                enqueued,
            }
        }
    }

    impl AudioPlaybackHalf for FakePlaybackHalf {
        fn playback_sample_rate_hz(&self) -> u32 {
            self.sample_rate_hz
        }

        fn write_playback_slice(
            &mut self,
            turn_id: TurnId,
            chunk: &AudioChunk,
            max_wait: Duration,
        ) -> Result<bool, PortError> {
            self.written.push((turn_id, chunk.clone(), max_wait));
            Ok(self.sync_dac)
        }

        fn enqueued_samples(&self) -> Option<u64> {
            self.enqueued
        }
    }

    struct AmplitudeVad {
        frame_samples: usize,
        next_frame: u64,
    }

    impl VadPort for AmplitudeVad {
        fn info(&self) -> VadInfo {
            VadInfo {
                sample_rate: 16_000,
                frame_samples: self.frame_samples,
            }
        }

        fn feed(&mut self, samples: &[f32]) -> Result<VadFrames, PortError> {
            let peak = samples
                .iter()
                .copied()
                .map(f32::abs)
                .fold(0.0_f32, f32::max);
            let prob = if peak >= 0.25 { 0.95 } else { 0.02 };
            let first_frame = self.next_frame;
            self.next_frame = self.next_frame.saturating_add(1);
            Ok(VadFrames {
                probs: vec![prob],
                first_frame,
            })
        }

        fn flush(&mut self) {}

        fn reset(&mut self) {
            self.next_frame = 0;
        }
    }

    struct StaticTranscriber(&'static str);

    impl TranscriberPort for StaticTranscriber {
        fn transcribe(
            &mut self,
            _turn_id: TurnId,
            _pcm: &[f32],
            _sample_rate_hz: u32,
        ) -> Result<String, PortError> {
            Ok(self.0.to_owned())
        }
    }

    struct StaticLlm(&'static str);

    impl LlmClient for StaticLlm {
        fn stream_response(
            &mut self,
            _turn_id: TurnId,
            _messages: &[ChatMessage],
            _cancel: &dyn CancelCheck,
            on_event: &mut dyn FnMut(ResponderEvent),
        ) -> Result<(), PortError> {
            on_event(ResponderEvent::TextDelta(self.0.to_owned()));
            on_event(ResponderEvent::TurnComplete);
            Ok(())
        }
    }

    struct StaticTts {
        chunk: AudioChunk,
    }

    impl TtsEngine for StaticTts {
        fn synthesize_clause(
            &mut self,
            _turn_id: TurnId,
            _clause_text: &str,
            _cancel: &dyn CancelCheck,
            on_chunk: &mut dyn FnMut(AudioChunk),
        ) -> Result<(), PortError> {
            on_chunk(self.chunk.clone());
            Ok(())
        }
    }

    fn test_engine_config(max_turns: Option<usize>) -> VoiceEngineConfig {
        VoiceEngineConfig {
            session: SessionConfig {
                pre_roll_frames: 2,
                onset_voiced_frames: 2,
                silence_hysteresis_frames: 2,
                barge_in_duck_frames: 2,
                barge_in_voiced_frames: 2,
                vad_speech_threshold: 0.5,
                barge_in_speech_threshold: 0.7,
                clause: ClauseSplitterConfig {
                    min_first_clause_chars: 5,
                    ..ClauseSplitterConfig::default()
                },
                ..SessionConfig::default()
            },
            tts_queue_capacity: 4,
            playback_queue_capacity: 8,
            playback_slice_ms: 20,
            playback_write_timeout: Duration::from_millis(250),
            poll_interval: Duration::from_millis(1),
            max_turns,
            ..VoiceEngineConfig::default()
        }
    }

    fn synthetic_turn_chunks(frame_samples: usize) -> Vec<AudioChunk> {
        // Two voiced frames (64 ms total -> >= 1 voiced 50 ms meter window) followed by
        // four silent frames (128 ms total -> triggers silence hysteresis and >= 1 silent window).
        let mut chunks = Vec::new();
        for _ in 0..2 {
            chunks.push(AudioChunk {
                pcm: vec![0.4_f32; frame_samples],
                sample_rate_hz: 16_000,
            });
        }
        for _ in 0..4 {
            chunks.push(AudioChunk {
                pcm: vec![0.0_f32; frame_samples],
                sample_rate_hz: 16_000,
            });
        }
        chunks
    }

    fn test_ports() -> EnginePorts<AmplitudeVad, StaticTranscriber, StaticLlm, StaticTts> {
        EnginePorts {
            vad: AmplitudeVad {
                frame_samples: SessionConfig::default().frame_samples,
                next_frame: 0,
            },
            transcriber: StaticTranscriber("hello there"),
            llm: StaticLlm("General Kenobi."),
            tts: StaticTts {
                chunk: AudioChunk {
                    pcm: vec![0.35_f32; 1_440], // 60 ms at 24 kHz -> >= 1 meter window
                    sample_rate_hz: 24_000,
                },
            },
        }
    }

    #[test]
    fn public_types_satisfy_bounds_and_default_observer_noops() {
        assert_send::<LiveSession>();
        assert_clone_send_sync::<LiveStopper>();
        assert_live_observer_bounds::<DefaultNoopObserver>();

        let obs = DefaultNoopObserver;
        let report = TurnReport::from_turn(
            TurnId::new(1),
            TurnOutcome::Completed,
            TurnTimings {
                speech_start_ms: Some(10),
                vad_end_ms: Some(20),
                stt_done_ms: Some(30),
                llm_ttft_ms: Some(40),
                first_clause_ms: Some(50),
                tts_ttfa_ms: Some(60),
                dac_first_sample_ms: Some(70),
                barge_in_cutoff_ms: None,
            },
        );
        obs.on_transition(SessionState::Idle, SessionState::UserSpeaking, 10);
        obs.on_turn_report(&report);
        obs.on_audio_level(AudioLevelSource::Mic, 0.5);
        obs.on_audio_level(AudioLevelSource::Speaker, 0.25);

        let mut config = test_live_config(None);
        config.engine.max_turns = Some(0);
        let err = start_live(config, Arc::new(DefaultNoopObserver))
            .expect_err("invalid max_turns must fail before opening audio");
        assert!(
            matches!(err, PortError::Failed(_)),
            "expected PortError::Failed for invalid LiveConfig, got {err:?}"
        );
    }

    #[test]
    fn metering_wrappers_forward_all_capture_and_playback_methods() {
        let observer = Arc::new(RecordingObserver::default());
        let expected_chunk = AudioChunk {
            pcm: vec![0.1_f32; 160],
            sample_rate_hz: 16_000,
        };
        let mut fake_capture = FakeCaptureHalf::new(16_000, [expected_chunk.clone()], true);
        fake_capture.last_rendered = Some(TurnId::new(7));
        fake_capture.consumed = Some(4_321);

        let mut capture = MeteringCaptureHalf::new(fake_capture, Arc::clone(&observer));
        assert_eq!(
            capture.capture_sample_rate_hz(),
            16_000,
            "capture_sample_rate_hz forwards"
        );
        assert_eq!(
            capture.last_rendered_turn_id(),
            Some(TurnId::new(7)),
            "last_rendered_turn_id forwards"
        );
        assert_eq!(
            capture.consumed_samples(),
            Some(4_321),
            "consumed_samples forwards"
        );
        assert!(!capture.is_capture_eof(), "is_capture_eof forwards false");

        let read = capture.read_capture().expect("read_capture forwards Ok");
        assert_eq!(read, Some(expected_chunk), "read_capture forwards chunk");
        assert_eq!(
            capture.read_capture().expect("second read_capture"),
            None,
            "second read_capture returns None"
        );
        assert!(capture.is_capture_eof(), "is_capture_eof forwards true");

        capture
            .flush_playback(TurnId::new(9))
            .expect("flush_playback forwards Ok");
        capture.set_playback_ducked(true);
        capture.set_playback_ducked(false);
        assert_eq!(
            capture.inner.flushed,
            vec![TurnId::new(9)],
            "flush_playback recorded turn id on inner"
        );
        assert_eq!(
            capture.inner.ducked,
            vec![true, false],
            "set_playback_ducked recorded both states on inner"
        );

        let fake_playback = FakePlaybackHalf::new(24_000, true, Some(9_876));
        let mut playback = MeteringPlaybackHalf::new(fake_playback, observer);
        assert_eq!(
            playback.playback_sample_rate_hz(),
            24_000,
            "playback_sample_rate_hz forwards"
        );
        assert_eq!(
            playback.enqueued_samples(),
            Some(9_876),
            "enqueued_samples forwards"
        );

        let pb_chunk = AudioChunk {
            pcm: vec![0.2_f32; 240],
            sample_rate_hz: 24_000,
        };
        let wait = Duration::from_millis(42);
        let sync_dac = playback
            .write_playback_slice(TurnId::new(3), &pb_chunk, wait)
            .expect("write_playback_slice forwards Ok");
        assert!(sync_dac, "write_playback_slice forwards sync_dac return");
        assert_eq!(
            playback.inner.written,
            vec![(TurnId::new(3), pb_chunk, wait)],
            "write_playback_slice forwarded turn id, chunk, and timeout"
        );
    }

    #[test]
    fn metering_wrappers_emit_expected_levels_for_non_silent_and_silence() {
        let observer = Arc::new(RecordingObserver::default());
        let loud_mic = vec![0.25_f32; 800]; // 50 ms at 16 kHz
        let silent_mic = vec![0.0_f32; 800];
        let loud_spk = vec![0.25_f32; 1_200]; // 50 ms at 24 kHz
        let silent_spk = vec![0.0_f32; 1_200];

        let expected_mic = meter_reading_to_f32(
            Meter::new(1, 16_000)
                .feed(&loud_mic)
                .expect("50 ms loud mic emits reading"),
        );
        let expected_spk = meter_reading_to_f32(
            Meter::new(1, 24_000)
                .feed(&loud_spk)
                .expect("50 ms loud speaker emits reading"),
        );

        let fake_capture = FakeCaptureHalf::new(
            16_000,
            [
                AudioChunk {
                    pcm: loud_mic,
                    sample_rate_hz: 16_000,
                },
                AudioChunk {
                    pcm: silent_mic,
                    sample_rate_hz: 16_000,
                },
            ],
            true,
        );
        let mut capture = MeteringCaptureHalf::new(fake_capture, Arc::clone(&observer));
        drop(capture.read_capture().expect("loud mic read"));
        drop(capture.read_capture().expect("silent mic read"));

        let fake_playback = FakePlaybackHalf::new(24_000, true, None);
        let mut playback = MeteringPlaybackHalf::new(fake_playback, Arc::clone(&observer));
        let wait = Duration::from_millis(50);
        for pcm in [loud_spk, silent_spk] {
            let chunk = AudioChunk {
                pcm,
                sample_rate_hz: 24_000,
            };
            let _: bool = playback
                .write_playback_slice(TurnId::new(1), &chunk, wait)
                .expect("speaker write");
        }

        let levels = observer.levels.lock().expect("levels mutex").clone();
        assert_eq!(levels.len(), 4, "two mic levels and two speaker levels");
        let expected = [
            (AudioLevelSource::Mic, expected_mic, true),
            (AudioLevelSource::Mic, 0.0_f32, false),
            (AudioLevelSource::Speaker, expected_spk, true),
            (AudioLevelSource::Speaker, 0.0_f32, false),
        ];
        for ((actual_src, actual_lvl), (exp_src, exp_lvl, non_silent)) in
            levels.into_iter().zip(expected)
        {
            assert_eq!(actual_src, exp_src, "level source matches");
            if non_silent {
                assert!(
                    actual_lvl > 0.0 && actual_lvl <= 1.0,
                    "non-silent {actual_src:?} level in (0.0, 1.0], got {actual_lvl}"
                );
            }
            assert_eq!(
                actual_lvl.to_bits(),
                exp_lvl.to_bits(),
                "{actual_src:?} level matches scriber_core::level::Meter"
            );
        }
    }

    #[test]
    fn metering_rate_stays_at_most_20hz_including_mismatched_playback_sample_rates() {
        // Capture: 1 second at 16 kHz as fifty 20 ms chunks (320 samples each).
        let mic_obs = Arc::new(RecordingObserver::default());
        let mic_chunks = (0..50).map(|_| AudioChunk {
            pcm: vec![0.2_f32; 320],
            sample_rate_hz: 16_000,
        });
        let mut capture = MeteringCaptureHalf::new(
            FakeCaptureHalf::new(16_000, mic_chunks, true),
            Arc::clone(&mic_obs),
        );
        for _ in 0..50 {
            drop(capture.read_capture().expect("read 20 ms capture chunk"));
        }
        let mic_count = mic_obs.levels.lock().expect("mic levels").len();
        assert!(
            (1..=20).contains(&mic_count),
            "mic levels per second must be in 1..=20, got {mic_count}"
        );

        // Playback cases: matching (24 kHz / 24 kHz), higher chunk rate (hw 16 kHz, chunk 48 kHz),
        // and lower chunk rate (hw 48 kHz, chunk 24 kHz).
        let cases = [
            ("matching_24k", 24_000_u32, 24_000_u32, 50_usize, 480_usize),
            (
                "higher_chunk_48k",
                16_000_u32,
                48_000_u32,
                100_usize,
                480_usize,
            ),
            (
                "lower_chunk_24k",
                48_000_u32,
                24_000_u32,
                50_usize,
                480_usize,
            ),
        ];
        for (label, hw_rate, chunk_rate, chunk_count, chunk_samples) in cases {
            let obs = Arc::new(RecordingObserver::default());
            let mut playback = MeteringPlaybackHalf::new(
                FakePlaybackHalf::new(hw_rate, true, None),
                Arc::clone(&obs),
            );
            let chunk = AudioChunk {
                pcm: vec![0.2_f32; chunk_samples],
                sample_rate_hz: chunk_rate,
            };
            for _ in 0..chunk_count {
                let _: bool = playback
                    .write_playback_slice(TurnId::new(1), &chunk, Duration::from_millis(20))
                    .expect("write sub-50 ms playback chunk");
            }
            let count = obs.levels.lock().expect("speaker levels").len();
            assert_eq!(
                count, 20,
                "case {label}: expected 20 speaker readings for 1 s of sub-50 ms audio, got {count}"
            );
        }
    }

    #[test]
    fn live_stopper_terminates_session_while_other_thread_blocks_in_join() {
        let capture = FakeCaptureHalf::new(16_000, [], false);
        let playback = FakePlaybackHalf::new(24_000, true, None);
        let session = spawn_live_session(
            test_engine_config(None),
            capture,
            playback,
            test_ports(),
            MonotonicClock::new(),
            None,
            Arc::new(DefaultNoopObserver),
        )
        .expect("spawn idle live session");

        let stopper = session.stopper();
        let barrier = Arc::new(Barrier::new(2));
        let join_barrier = Arc::clone(&barrier);

        let join_thread = thread::spawn(move || {
            let _wait: std::sync::BarrierWaitResult = join_barrier.wait();
            session.join()
        });

        let _wait: std::sync::BarrierWaitResult = barrier.wait();
        thread::sleep(Duration::from_millis(10));
        stopper.stop();

        let summary = join_thread
            .join()
            .expect("join thread must not panic")
            .expect("stopped session returns Ok(EngineSummary)");
        assert_eq!(
            summary.final_state,
            SessionState::Idle,
            "stopped idle session ends in Idle"
        );
    }

    #[test]
    fn observer_is_dropped_on_stop_before_join_is_called() {
        struct ChannelObserver {
            tx: Mutex<mpsc::Sender<TurnReport>>,
        }

        impl LiveObserver for ChannelObserver {
            fn on_turn_report(&self, report: &TurnReport) {
                if let Ok(tx) = self.tx.lock() {
                    drop(tx.send(report.clone()));
                }
            }
        }

        let (tx, rx) = mpsc::channel::<TurnReport>();
        let observer = Arc::new(ChannelObserver { tx: Mutex::new(tx) });
        let capture = FakeCaptureHalf::new(16_000, [], false);
        let playback = FakePlaybackHalf::new(24_000, true, None);

        let session = spawn_live_session(
            test_engine_config(None),
            capture,
            playback,
            test_ports(),
            MonotonicClock::new(),
            None,
            observer,
        )
        .expect("spawn live session");

        session.stop();
        let recv_result = rx.recv_timeout(Duration::from_secs(5));
        assert_eq!(
            recv_result,
            Err(RecvTimeoutError::Disconnected),
            "observer must drop and disconnect sender while LiveSession is still alive before join()"
        );

        let summary = session.join().expect("join after stop returns Ok");
        assert_eq!(
            summary.final_state,
            SessionState::Idle,
            "stopped session ends in Idle"
        );
    }

    fn assert_live_observer_received_full_turn(observer: &RecordingObserver, label: &str) {
        let transitions = observer
            .transitions
            .lock()
            .expect("transitions mutex")
            .clone();
        assert!(
            transitions
                .iter()
                .any(|(prev, next, _)| *prev == SessionState::Idle
                    && *next == SessionState::UserSpeaking),
            "{label}: expected Idle -> UserSpeaking transition, got {transitions:?}"
        );
        assert!(
            transitions
                .iter()
                .any(|(_, next, _)| matches!(next, SessionState::Thinking { .. })),
            "{label}: expected Thinking transition, got {transitions:?}"
        );
        assert!(
            transitions
                .iter()
                .any(|(_, next, _)| matches!(next, SessionState::Speaking { .. })),
            "{label}: expected Speaking transition, got {transitions:?}"
        );
        assert!(
            transitions
                .last()
                .is_some_and(|(_, next, _)| *next == SessionState::Idle),
            "{label}: expected final transition to Idle, got {transitions:?}"
        );

        let reports = observer.reports.lock().expect("reports mutex").clone();
        assert_eq!(reports.len(), 1, "{label}: expected one TurnReport");
        assert_eq!(
            reports[0].outcome,
            TurnReportOutcome::Completed,
            "{label}: expected completed TurnReport"
        );

        let phrases = observer.phrases.lock().expect("phrases mutex").clone();
        assert_eq!(phrases.len(), 1, "{label}: expected one phrase");
        assert_eq!(
            Some(phrases[0].text.as_str()),
            reports[0].assistant_text.as_deref(),
            "{label}: the phrase is the reply"
        );
        assert!(phrases[0].starts_sentence, "{label}: starts a sentence");

        let levels = observer.levels.lock().expect("levels mutex").clone();
        assert!(
            levels
                .iter()
                .any(|(src, lvl)| *src == AudioLevelSource::Mic && *lvl > 0.0 && *lvl <= 1.0),
            "{label}: expected non-silent Mic level, got {levels:?}"
        );
        assert!(
            levels
                .iter()
                .any(|(src, lvl)| *src == AudioLevelSource::Mic
                    && lvl.to_bits() == 0.0_f32.to_bits()),
            "{label}: expected silent Mic level, got {levels:?}"
        );
        assert!(
            levels
                .iter()
                .any(|(src, lvl)| *src == AudioLevelSource::Speaker && *lvl > 0.0 && *lvl <= 1.0),
            "{label}: expected non-silent Speaker level, got {levels:?}"
        );
    }

    #[test]
    fn spawn_live_session_delivers_callbacks_without_session_log() {
        let engine_cfg = test_engine_config(Some(1));
        let capture = FakeCaptureHalf::new(
            16_000,
            synthetic_turn_chunks(engine_cfg.session.frame_samples),
            true,
        );
        let playback = FakePlaybackHalf::new(24_000, true, None);
        let observer = Arc::new(RecordingObserver::default());

        let session = spawn_live_session(
            engine_cfg,
            capture,
            playback,
            test_ports(),
            MonotonicClock::new(),
            None,
            Arc::clone(&observer),
        )
        .expect("spawn no-log live session");

        let summary = session.join().expect("no-log live session completes");
        assert_eq!(summary.completed_turns, 1, "one completed turn");
        assert_live_observer_received_full_turn(&observer, "no-log");
    }

    #[test]
    fn spawn_live_session_delivers_callbacks_and_writes_events_and_wav_with_session_log() {
        let dir = tempdir().expect("create tempdir");
        let engine_cfg = test_engine_config(Some(1));
        let mut config = test_live_config(Some(dir.path().to_path_buf()));
        config.engine = engine_cfg.clone();
        let mut stderr = Vec::new();
        let session_log = open_live_session_log(dir.path(), &config, Some(&mut stderr))
            .expect("open live session log");
        let log_dir = session_log.dir().to_path_buf();
        let events_path = session_log.events_path().to_path_buf();
        let mic_wav_path = session_log.mic_wav_path().to_path_buf();

        let stderr_text = String::from_utf8(stderr).expect("utf-8 stderr");
        assert_eq!(
            stderr_text,
            format!("session_log={}\n", log_dir.display()),
            "stderr prints exact session_log path line"
        );

        let capture = FakeCaptureHalf::new(
            16_000,
            synthetic_turn_chunks(engine_cfg.session.frame_samples),
            true,
        );
        let playback = FakePlaybackHalf::new(24_000, true, None);
        let observer = Arc::new(RecordingObserver::default());

        let session = spawn_live_session(
            engine_cfg,
            capture,
            playback,
            test_ports(),
            MonotonicClock::new(),
            Some(session_log),
            Arc::clone(&observer),
        )
        .expect("spawn logged live session");

        let summary = session.join().expect("logged live session completes");
        assert_eq!(summary.completed_turns, 1, "one completed turn");
        assert_live_observer_received_full_turn(&observer, "with-log");

        let events_raw = fs::read_to_string(&events_path).expect("read events.jsonl");
        let records: Vec<SessionLogRecord> = events_raw
            .lines()
            .map(|line| serde_json::from_str(line).expect("parse events.jsonl line"))
            .collect();
        assert!(
            matches!(records.first(), Some(SessionLogRecord::SessionStart { .. })),
            "events.jsonl starts with SessionStart"
        );
        assert!(
            records
                .iter()
                .any(|rec| matches!(rec, SessionLogRecord::Transition { .. })),
            "events.jsonl contains Transition records"
        );
        assert!(
            records
                .iter()
                .any(|rec| matches!(rec, SessionLogRecord::Turn { .. })),
            "events.jsonl contains Turn record"
        );
        assert!(
            records.iter().all(|rec| matches!(
                rec,
                SessionLogRecord::SessionStart { .. }
                    | SessionLogRecord::Transition { .. }
                    | SessionLogRecord::Turn { .. }
            )),
            "phrases are not logged: {records:?}"
        );

        let decoded_wav = decode_wav_to_16khz_mono(&mic_wav_path).expect("decode mic.wav");
        assert_eq!(
            decoded_wav.pcm_16khz_mono.len(),
            6 * SessionConfig::default().frame_samples,
            "mic.wav contains all captured samples"
        );
    }
    const TEXT_TURN_TIMEOUT: Duration = Duration::from_secs(5);

    #[derive(Debug, PartialEq, Eq)]
    enum TextTurnEvent {
        State(SessionState),
        Flushed(TurnId),
        Report(u64, TurnReportOutcome),
    }

    struct TextTurnObserver {
        order: mpsc::Sender<TextTurnEvent>,
        reports: mpsc::Sender<TurnReport>,
        states: mpsc::Sender<SessionState>,
        phrases: mpsc::Sender<String>,
    }

    impl LiveObserver for TextTurnObserver {
        fn on_turn_report(&self, report: &TurnReport) {
            drop(
                self.order
                    .send(TextTurnEvent::Report(report.turn_id, report.outcome)),
            );
            drop(self.reports.send(report.clone()));
        }

        fn on_transition(&self, _previous: SessionState, next: SessionState, _timestamp_ms: u64) {
            drop(self.order.send(TextTurnEvent::State(next)));
            let _result = self.states.send(next);
        }

        fn on_phrase_heard(&self, phrase: &HeardPhrase) {
            drop(self.phrases.send(phrase.text.clone()));
        }
    }

    struct TextTurnCapture {
        order: mpsc::Sender<TextTurnEvent>,
        chunks: mpsc::Receiver<AudioChunk>,
        flushes: mpsc::Sender<TurnId>,
    }

    impl AudioCaptureHalf for TextTurnCapture {
        fn capture_sample_rate_hz(&self) -> u32 {
            16_000
        }

        fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError> {
            Ok(self.chunks.try_recv().ok())
        }

        fn flush_playback(&mut self, turn_id: TurnId) -> Result<(), PortError> {
            drop(self.order.send(TextTurnEvent::Flushed(turn_id)));
            let _result = self.flushes.send(turn_id);
            Ok(())
        }
    }

    struct UnexpectedAsr;

    impl TranscriberPort for UnexpectedAsr {
        fn transcribe(&mut self, _: TurnId, _: &[f32], _: u32) -> Result<String, PortError> {
            panic!("text commands must skip ASR");
        }
    }

    struct TextTurnLlm(mpsc::Sender<Vec<ChatMessage>>);

    impl LlmClient for TextTurnLlm {
        fn stream_response(
            &mut self,
            turn_id: TurnId,
            messages: &[ChatMessage],
            cancel: &dyn CancelCheck,
            on_event: &mut dyn FnMut(ResponderEvent),
        ) -> Result<(), PortError> {
            drop(self.0.send(messages.to_vec()));
            StaticLlm("A spoken reply.").stream_response(turn_id, messages, cancel, on_event)
        }
    }

    struct TextTurnTts(mpsc::Sender<String>);

    impl TtsEngine for TextTurnTts {
        fn synthesize_clause(
            &mut self,
            _: TurnId,
            clause_text: &str,
            _: &dyn CancelCheck,
            on_chunk: &mut dyn FnMut(AudioChunk),
        ) -> Result<(), PortError> {
            drop(self.0.send(clause_text.to_owned()));
            on_chunk(AudioChunk {
                pcm: vec![0.3; 480],
                sample_rate_hz: 24_000,
            });
            Ok(())
        }
    }

    struct TextTurnHarness {
        order: mpsc::Receiver<TextTurnEvent>,
        session: LiveSession,
        chunks: mpsc::Sender<AudioChunk>,
        flushes: mpsc::Receiver<TurnId>,
        reports: mpsc::Receiver<TurnReport>,
        states: mpsc::Receiver<SessionState>,
        phrases: mpsc::Receiver<String>,
        prompts: mpsc::Receiver<Vec<ChatMessage>>,
        clauses: mpsc::Receiver<String>,
    }

    impl TextTurnHarness {
        fn start(hold_playback: bool, log: Option<SessionLog>) -> Self {
            let (order_tx, order) = mpsc::channel();
            let (chunks, capture_rx) = mpsc::channel();
            let (flush_tx, flushes) = mpsc::channel();
            let (report_tx, reports) = mpsc::channel();
            let (state_tx, states) = mpsc::channel();
            let (phrase_tx, phrases) = mpsc::channel();
            let (prompt_tx, prompts) = mpsc::channel();
            let (clause_tx, clauses) = mpsc::channel();
            let mut config = test_engine_config(None);
            config.pronunciation_lexicon = crate::vocab::PronunciationLexicon::from_map(
                &[("Chie".to_owned(), "Chee-eh".to_owned())].into(),
            );
            let session = spawn_live_session(
                config,
                TextTurnCapture {
                    order: order_tx.clone(),
                    chunks: capture_rx,
                    flushes: flush_tx,
                },
                FakePlaybackHalf::new(24_000, true, hold_playback.then_some(480)),
                EnginePorts {
                    vad: test_ports().vad,
                    transcriber: UnexpectedAsr,
                    llm: TextTurnLlm(prompt_tx),
                    tts: TextTurnTts(clause_tx),
                },
                MonotonicClock::new(),
                log,
                Arc::new(TextTurnObserver {
                    order: order_tx,
                    reports: report_tx,
                    states: state_tx,
                    phrases: phrase_tx,
                }),
            )
            .expect("spawn text-turn session");
            Self {
                order,
                session,
                chunks,
                flushes,
                reports,
                states,
                phrases,
                prompts,
                clauses,
            }
        }

        fn voice_onset(&self) {
            self.chunks
                .send(AudioChunk {
                    pcm: vec![0.4; SessionConfig::default().frame_samples.saturating_mul(2)],
                    sample_rate_hz: 16_000,
                })
                .expect("send voiced capture frames");
        }

        fn report(&self) -> TurnReport {
            self.reports
                .recv_timeout(TEXT_TURN_TIMEOUT)
                .expect("turn report")
        }

        fn expect_state(&self, state: SessionState) {
            assert_eq!(self.states.recv_timeout(TEXT_TURN_TIMEOUT), Ok(state));
        }
    }

    #[test]
    fn live_text_turns_share_playback_captions_and_log() {
        let dir = tempdir().expect("session log tempdir");
        let config = test_live_config(Some(dir.path().to_path_buf()));
        let log = open_live_session_log(dir.path(), &config, None).expect("session log");
        let events_path = log.events_path().to_path_buf();
        let live = TextTurnHarness::start(false, Some(log));

        let exact = "Hello Chie. Another sentence";
        assert_eq!(live.session.say(exact), Ok(true));
        let report = live.report();
        assert_eq!(report.outcome, TurnReportOutcome::Completed);
        assert_eq!(report.assistant_text.as_deref(), Some(exact));
        assert!(report.user_transcript.is_none());
        assert!(report.llm_ttft_ms.is_none());
        let turn_id = TurnId::new(1);
        live.expect_state(SessionState::Thinking { turn_id });
        live.expect_state(SessionState::Speaking { turn_id });
        live.expect_state(SessionState::Idle);
        for (spoken, caption) in [
            ("Hello Chee-eh.", "Hello Chie."),
            ("Another sentence", "Another sentence"),
        ] {
            assert_eq!(live.clauses.try_recv().as_deref(), Ok(spoken));
            assert_eq!(live.phrases.try_recv().as_deref(), Ok(caption));
        }
        assert!(live.clauses.try_recv().is_err());
        assert!(live.prompts.try_recv().is_err());

        assert_eq!(live.session.submit_text("A typed question?"), Ok(true));
        assert_eq!(live.report().outcome, TurnReportOutcome::Completed);
        let user = ChatMessage::user("A typed question?");
        assert_eq!(
            live.prompts.try_recv().expect("first prompt"),
            std::slice::from_ref(&user)
        );
        assert_eq!(live.clauses.try_recv().as_deref(), Ok("A spoken reply."));

        assert_eq!(live.session.submit_text("Follow-up?"), Ok(true));
        assert_eq!(live.report().outcome, TurnReportOutcome::Completed);
        assert_eq!(
            live.prompts.try_recv().expect("second prompt"),
            [
                user,
                ChatMessage::assistant("A spoken reply."),
                ChatMessage::user("Follow-up?"),
            ]
        );

        for result in [live.session.say("  "), live.session.submit_text("\t")] {
            assert!(matches!(result, Err(PortError::Failed(_))));
        }
        live.session.stop();
        for result in [
            live.session.say(exact),
            live.session.submit_text("Follow-up?"),
        ] {
            assert!(matches!(result, Err(PortError::Unavailable(_))));
        }
        let summary = live.session.join().expect("stop text session");
        assert_eq!(summary.completed_turns, 3);
        let records = fs::read_to_string(events_path).expect("read events log");
        assert!(records.lines().any(|line| matches!(
            serde_json::from_str::<SessionLogRecord>(line),
            Ok(SessionLogRecord::Turn { report: logged })
                if logged.user_transcript.as_deref() == Some("A typed question?")
                && logged.assistant_text.as_deref() == Some("A spoken reply.")
        )));
    }

    #[test]
    fn live_text_commands_from_the_same_session_observer_fail_without_stalling() {
        struct ReentrantObserver {
            session: std::sync::OnceLock<std::sync::Weak<LiveSession>>,
            results: mpsc::Sender<[Result<bool, PortError>; 2]>,
        }

        impl LiveObserver for ReentrantObserver {
            fn on_turn_report(&self, _: &TurnReport) {
                let session = self
                    .session
                    .get()
                    .and_then(std::sync::Weak::upgrade)
                    .expect("live session registered");
                let results = [session.say("Replay."), session.submit_text("Question?")];
                drop(session);
                self.results.send(results).expect("report callback results");
            }
        }

        let (result_tx, replies) = mpsc::channel();
        let observer = Arc::new(ReentrantObserver {
            session: std::sync::OnceLock::new(),
            results: result_tx,
        });
        let session = Arc::new(
            spawn_live_session(
                test_engine_config(None),
                FakeCaptureHalf::new(16_000, [], false),
                FakePlaybackHalf::new(24_000, true, None),
                test_ports(),
                MonotonicClock::new(),
                None,
                Arc::clone(&observer),
            )
            .expect("start session"),
        );
        observer
            .session
            .set(Arc::downgrade(&session))
            .expect("register session once");

        for _ in 0..2 {
            assert_eq!(session.say("Read this."), Ok(true));
            let results = replies
                .recv_timeout(TEXT_TURN_TIMEOUT)
                .expect("callback returned");
            for result in results {
                assert!(
                    matches!(result, Err(PortError::Failed(message)) if message.contains("observer callback"))
                );
            }
        }
        session.stop();
        let summary = Arc::try_unwrap(session)
            .expect("callback released session")
            .join()
            .expect("session still joins");
        assert_eq!(summary.completed_turns, 2);
    }

    #[test]
    fn live_text_commands_interrupt_playing_replies_and_yield_to_the_microphone() {
        for user_turn in [false, true] {
            let live = TextTurnHarness::start(true, None);
            assert_eq!(live.session.submit_text("First question?"), Ok(true));
            let turn_id = TurnId::new(1);
            live.expect_state(SessionState::Thinking { turn_id });
            live.expect_state(SessionState::Speaking { turn_id });
            let accepted = if user_turn {
                live.session.submit_text("New question?")
            } else {
                live.session.say("Read again.")
            };
            assert_eq!(accepted, Ok(true));
            let report = live.report();
            assert_eq!(report.turn_id, 1);
            assert_eq!(report.outcome, TurnReportOutcome::Interrupted);
            assert_eq!(live.flushes.try_recv(), Ok(turn_id));

            let new_turn = TurnId::new(2);
            live.expect_state(SessionState::Thinking { turn_id: new_turn });
            live.expect_state(SessionState::Speaking { turn_id: new_turn });
            for event in [
                TextTurnEvent::State(SessionState::Thinking { turn_id }),
                TextTurnEvent::State(SessionState::Speaking { turn_id }),
                TextTurnEvent::State(SessionState::Thinking { turn_id: new_turn }),
                TextTurnEvent::Flushed(turn_id),
                TextTurnEvent::Report(1, TurnReportOutcome::Interrupted),
                TextTurnEvent::State(SessionState::Speaking { turn_id: new_turn }),
            ] {
                assert_eq!(live.order.recv_timeout(TEXT_TURN_TIMEOUT), Ok(event));
            }
            live.voice_onset();
            live.expect_state(SessionState::UserSpeaking);
            let barged_in = live.report();
            assert_eq!(barged_in.turn_id, 2);
            assert_eq!(barged_in.outcome, TurnReportOutcome::Interrupted);
            assert_eq!(live.flushes.try_recv(), Ok(new_turn));
            for event in [
                TextTurnEvent::State(SessionState::UserSpeaking),
                TextTurnEvent::Flushed(new_turn),
                TextTurnEvent::Report(2, TurnReportOutcome::Interrupted),
            ] {
                assert_eq!(live.order.recv_timeout(TEXT_TURN_TIMEOUT), Ok(event));
            }

            assert_eq!(live.session.say("Read again."), Ok(false));
            assert_eq!(live.session.submit_text("New question?"), Ok(false));
            assert!(live.reports.try_recv().is_err());
            assert!(live.flushes.try_recv().is_err());
            assert!(live.states.try_recv().is_err());
            live.session.stop();
            let summary = live.session.join().expect("stop while user speaking");
            assert_eq!(summary.interrupted_turns, 2);
        }
    }
}
