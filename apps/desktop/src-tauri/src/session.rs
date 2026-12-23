//! Live session lifecycle controller, event payloads, and `LiveObserver` adapter.

use std::sync::{Arc, LazyLock, Mutex};
use std::thread::{self, JoinHandle};

use regex::Regex;
use serde::{Deserialize, Serialize};
use voice_core::{SessionState, ports::PortError};
use voice_engine::{
    AudioLevelSource, CliArgs, HeardPhrase, HeardWord, LiveObserver, LiveSession, LiveStopper,
    McpConnectReport, TalosProvider, build_live_config_with_provider, start_live,
};

/// Tauri event name carrying [`VoiceStatePayload`].
pub(crate) const EVENT_VOICE_STATE: &str = "voice://state";
/// Tauri event name carrying [`VoiceLevelPayload`].
pub(crate) const EVENT_VOICE_LEVEL: &str = "voice://level";
pub(crate) const EVENT_VOICE_WORD: &str = "voice://word";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct VoiceWordPayload {
    start: usize,
    end: usize,
}

fn word_offsets(text: &str, range: std::ops::Range<usize>) -> Option<VoiceWordPayload> {
    if range.is_empty() {
        return None;
    }
    let start = text.get(..range.start)?.encode_utf16().count();
    let end = text.get(..range.end)?.encode_utf16().count();
    Some(VoiceWordPayload { start, end })
}

/// Tauri event name carrying [`VoicePhrasePayload`].
pub(crate) const EVENT_VOICE_PHRASE: &str = "voice://phrase";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct VoicePhrasePayload {
    pub(crate) text: String,
    pub(crate) starts_sentence: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    words: Option<Vec<VoicePhraseWord>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct VoicePhraseWord {
    parts: Vec<VoicePhrasePart>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct VoicePhrasePart {
    text: String,
    reading: Option<String>,
}

fn phrase_words(
    text: &str,
    split: impl FnOnce(&str) -> Result<Vec<voice_engine::JapaneseWord>, String>,
) -> Option<Vec<VoicePhraseWord>> {
    static JAPANESE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"[\p{Hiragana}\p{Katakana}\p{Han}]").ok());
    if !JAPANESE.as_ref()?.is_match(text) {
        return None;
    }

    Some(
        split(text)
            .ok()?
            .into_iter()
            .map(|word| VoicePhraseWord {
                parts: word
                    .parts
                    .into_iter()
                    .map(|part| VoicePhrasePart {
                        text: part.text,
                        reading: part.reading,
                    })
                    .collect(),
            })
            .collect(),
    )
}

/// Tauri event name carrying the combined startup warning.
pub(crate) const EVENT_VOICE_MCP_UNAVAILABLE: &str = "voice://mcp-unavailable";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct VoiceMcpUnavailablePayload {
    pub(crate) servers: Vec<String>,
}

/// Tauri event name carrying [`VoiceEndedPayload`].
pub(crate) const EVENT_VOICE_ENDED: &str = "voice://ended";

/// Frontend orb state matching `VoiceState` in `apps/desktop/src/lib/types.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum VoiceState {
    /// Conversation requested; capture is not open yet.
    Starting,
    /// Waiting for user speech onset.
    Idle,
    /// Capturing active user speech.
    Listening,
    /// Transcribing, running LLM/tools, or waiting on background work.
    Thinking,
    /// Synthesizing or playing assistant speech.
    Speaking,
}

/// Event payload emitted on `voice://state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VoiceStatePayload {
    /// Current orb state.
    pub(crate) state: VoiceState,
}

/// Wire audio source matching `VoiceLevelPayload["source"]` in `apps/desktop/src/lib/types.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum VoiceLevelSource {
    /// Post-AEC microphone capture stream.
    Mic,
    /// Synthesized speaker playback stream.
    Speaker,
}

/// Event payload emitted on `voice://level`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct VoiceLevelPayload {
    /// Stream source (`"mic"` or `"speaker"`).
    pub(crate) source: VoiceLevelSource,
    /// Normalized audio level in `0.0..=1.0`.
    pub(crate) rms: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum VoiceEndedReason {
    AuthRefused,
    UnknownModel,
}

/// Event payload emitted on `voice://ended`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VoiceEndedPayload {
    /// Error message when startup or execution failed, or `None` on normal completion.
    pub(crate) error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<VoiceEndedReason>,
}

/// Exhaustively maps a [`SessionState`] to its frontend [`VoiceState`].
pub(crate) const fn map_session_state(state: SessionState) -> VoiceState {
    match state {
        SessionState::Idle => VoiceState::Idle,
        SessionState::UserSpeaking => VoiceState::Listening,
        SessionState::Thinking { .. } | SessionState::WaitingOnBackground { .. } => {
            VoiceState::Thinking
        }
        SessionState::Speaking { .. } => VoiceState::Speaking,
    }
}

/// Exhaustively maps an [`AudioLevelSource`] to its frontend [`VoiceLevelSource`].
pub(crate) const fn map_audio_level_source(source: AudioLevelSource) -> VoiceLevelSource {
    match source {
        AudioLevelSource::Mic => VoiceLevelSource::Mic,
        AudioLevelSource::Speaker => VoiceLevelSource::Speaker,
    }
}

/// Sink for desktop voice events (`voice://state`, `voice://level`, `voice://ended`).
pub(crate) trait EventEmitter: Send + Sync + 'static {
    /// Emits a `voice://state` event.
    fn emit_state(&self, payload: VoiceStatePayload);

    /// Emits a `voice://level` event.
    fn emit_level(&self, payload: VoiceLevelPayload);

    /// Emits a `voice://phrase` event.
    fn emit_phrase(&self, payload: VoicePhrasePayload);

    fn emit_word(&self, _payload: VoiceWordPayload) {}

    fn emit_mcp_unavailable(&self, payload: VoiceMcpUnavailablePayload);

    /// Emits a `voice://ended` event.
    fn emit_ended(&self, payload: VoiceEndedPayload);
}

/// [`LiveObserver`] forwarding state transitions and audio levels to an [`EventEmitter`].
pub(crate) struct BridgeObserver {
    phrase: Mutex<Option<HeardPhrase>>,
    aligner_model_dir: Option<std::path::PathBuf>,
    emitter: Arc<dyn EventEmitter>,
}

impl BridgeObserver {
    /// Creates an observer forwarding live session events to `emitter`.
    pub(crate) fn new(emitter: Arc<dyn EventEmitter>) -> Self {
        Self {
            emitter,
            phrase: Mutex::default(),
            aligner_model_dir: None,
        }
    }

    fn forward_phrase(&self, text: &str, starts_sentence: bool) {
        self.emitter.emit_phrase(VoicePhrasePayload {
            text: text.to_owned(),
            starts_sentence,
            words: phrase_words(text, voice_engine::split_japanese),
        });
    }
}

impl LiveObserver for BridgeObserver {
    fn on_mcp_reports(&self, reports: &[McpConnectReport]) {
        let servers: Vec<_> = reports
            .iter()
            .filter_map(|report| match report {
                McpConnectReport::Failed { name, .. } => Some(name.clone()),
                McpConnectReport::Connected { .. } => None,
            })
            .collect();
        if !servers.is_empty() {
            self.emitter
                .emit_mcp_unavailable(VoiceMcpUnavailablePayload { servers });
        }
    }

    fn on_phrase_heard(&self, phrase: &HeardPhrase) {
        if self.aligner_model_dir.is_some() {
            *self
                .phrase
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(phrase.clone());
        }
        self.forward_phrase(&phrase.text, phrase.starts_sentence);
    }

    fn on_word_heard(&self, word: &HeardWord) {
        let offsets = self
            .phrase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|phrase| phrase.turn_id == word.turn_id)
            .and_then(|phrase| word_offsets(&phrase.text, word.range.clone()));
        if let Some(payload) = offsets {
            self.emitter.emit_word(payload);
        }
    }

    fn on_transition(&self, _previous: SessionState, next: SessionState, _timestamp_ms: u64) {
        self.emitter.emit_state(VoiceStatePayload {
            state: map_session_state(next),
        });
    }

    fn on_audio_level(&self, source: AudioLevelSource, level: f32) {
        self.emitter.emit_level(VoiceLevelPayload {
            source: map_audio_level_source(source),
            rms: level,
        });
    }
}

/// Cross-thread stop handle abstraction for a running live session.
pub(crate) trait SessionStopper: Send + Sync + 'static {
    /// Requests the running session to stop without waiting for join.
    fn stop(&self);
}

/// Running live session handle owned by the background session thread.
pub(crate) trait RunningSession: Send + 'static {
    /// Returns a stop handle usable while another thread is blocked in [`Self::join`].
    fn stopper(&self) -> Box<dyn SessionStopper>;

    /// Waits for the session to terminate.
    fn join(self: Box<Self>) -> Result<(), String>;
}

/// Factory starting a live session from mapped [`CliArgs`] and a [`BridgeObserver`].
pub(crate) trait SessionStarter: Send + Sync + 'static {
    /// Starts a live session and returns its handle without blocking until completion.
    fn start(
        &self,
        args: CliArgs,
        provider: TalosProvider,
        observer: Arc<BridgeObserver>,
    ) -> Result<Box<dyn RunningSession>, PortError>;
}

struct ProductionStopper(LiveStopper);

impl SessionStopper for ProductionStopper {
    fn stop(&self) {
        self.0.stop();
    }
}

struct ProductionRunningSession(LiveSession);

impl RunningSession for ProductionRunningSession {
    fn stopper(&self) -> Box<dyn SessionStopper> {
        Box::new(ProductionStopper(self.0.stopper()))
    }

    fn join(self: Box<Self>) -> Result<(), String> {
        self.0
            .join()
            .map(|_summary| ())
            .map_err(|err| err.to_string())
    }
}

struct ProductionSessionStarter;

impl SessionStarter for ProductionSessionStarter {
    fn start(
        &self,
        args: CliArgs,
        provider: TalosProvider,
        observer: Arc<BridgeObserver>,
    ) -> Result<Box<dyn RunningSession>, PortError> {
        let mut config = build_live_config_with_provider(&args, provider)?;
        config
            .aligner_model_dir
            .clone_from(&observer.aligner_model_dir);
        start_live(config, observer).map(|session| -> Box<dyn RunningSession> {
            Box::new(ProductionRunningSession(session))
        })
    }
}

struct StopControlState {
    requested: bool,
    stopper: Option<Box<dyn SessionStopper>>,
}

struct StopControl {
    inner: Mutex<StopControlState>,
}

impl StopControl {
    fn new() -> Self {
        Self {
            inner: Mutex::new(StopControlState {
                requested: false,
                stopper: None,
            }),
        }
    }

    fn request_stop(&self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.requested = true;
        if let Some(ref stopper) = guard.stopper {
            stopper.stop();
        }
    }

    fn install_stopper(&self, stopper: Box<dyn SessionStopper>) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.requested {
            stopper.stop();
        }
        guard.stopper = Some(stopper);
    }
}

struct ActiveSlot {
    id: u64,
    stop_control: Arc<StopControl>,
    handle: JoinHandle<()>,
}

struct ControllerState {
    next_id: u64,
    active: Option<ActiveSlot>,
    finished_handles: Vec<JoinHandle<()>>,
    update_install_reserved: bool,
}

struct ActiveSlotGuard {
    state: Arc<Mutex<ControllerState>>,
    id: u64,
}

impl Drop for ActiveSlotGuard {
    fn drop(&mut self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.active.as_ref().is_some_and(|slot| slot.id == self.id)
            && let Some(slot) = guard.active.take()
        {
            guard.finished_handles.push(slot.handle);
        }
    }
}

/// A live conversation refused an update install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UpdateInstallRefused;

/// Enforces a single active live session and provides stop-and-join shutdown.
pub(crate) struct SessionController {
    starter: Arc<dyn SessionStarter>,
    state: Arc<Mutex<ControllerState>>,
}

impl SessionController {
    /// Creates a controller backed by [`voice_engine::start_live`].
    pub(crate) fn new_production() -> Self {
        Self::with_starter(Arc::new(ProductionSessionStarter))
    }

    /// Creates a controller backed by a custom [`SessionStarter`].
    pub(crate) fn with_starter(starter: Arc<dyn SessionStarter>) -> Self {
        Self {
            starter,
            state: Arc::new(Mutex::new(ControllerState {
                next_id: 1,
                active: None,
                finished_handles: Vec::new(),
                update_install_reserved: false,
            })),
        }
    }

    /// Starts a live session on a background thread if no session is currently active.
    #[cfg(test)]
    pub(crate) fn start(
        &self,
        args: CliArgs,
        emitter: Arc<dyn EventEmitter>,
    ) -> Result<(), String> {
        self.start_with_provider(args, TalosProvider::Ollama, emitter, None)
    }

    pub(crate) fn start_with_provider(
        &self,
        args: CliArgs,
        provider: TalosProvider,
        emitter: Arc<dyn EventEmitter>,
        aligner_model_dir: Option<std::path::PathBuf>,
    ) -> Result<(), String> {
        let drained = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut guard.finished_handles)
        };
        for handle in drained {
            drop(handle.join());
        }

        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.update_install_reserved {
            return Err("an update is being installed".to_owned());
        }
        if guard.active.is_some() {
            return Err("a conversation is already active".to_owned());
        }

        let id = guard.next_id;
        guard.next_id = guard.next_id.wrapping_add(1);
        let stop_control = Arc::new(StopControl::new());
        let worker_stop_control = Arc::clone(&stop_control);
        let starter = Arc::clone(&self.starter);
        let worker_state = Arc::clone(&self.state);

        let handle = thread::Builder::new()
            .name("voice-live-session".to_owned())
            .spawn(move || {
                let _slot_guard = ActiveSlotGuard {
                    state: worker_state,
                    id,
                };
                let mut observer = BridgeObserver::new(Arc::clone(&emitter));
                observer.aligner_model_dir = aligner_model_dir;
                let observer = Arc::new(observer);
                emitter.emit_state(VoiceStatePayload {
                    state: VoiceState::Starting,
                });
                let (error, reason) = match starter.start(args, provider, observer) {
                    Ok(session) => {
                        emitter.emit_state(VoiceStatePayload {
                            state: VoiceState::Idle,
                        });
                        worker_stop_control.install_stopper(session.stopper());
                        (session.join().err(), None)
                    }
                    Err(err) => {
                        let reason = match &err {
                            PortError::AuthRefused(_) => Some(VoiceEndedReason::AuthRefused),
                            PortError::UnknownModel(_) => Some(VoiceEndedReason::UnknownModel),
                            PortError::Cancelled
                            | PortError::Unavailable(_)
                            | PortError::Failed(_) => None,
                        };
                        (Some(err.to_string()), reason)
                    }
                };
                emitter.emit_ended(VoiceEndedPayload { error, reason });
            })
            .map_err(|err| format!("failed to spawn live session thread: {err}"))?;

        guard.active = Some(ActiveSlot {
            id,
            stop_control,
            handle,
        });
        Ok(())
    }

    /// Reserves the controller for an update install unless a conversation is live.
    ///
    /// The refusal covers the window after [`SessionController::stop`] but before the session
    /// thread has finished, because the active slot is only cleared by the thread itself. While
    /// the reservation is held, [`SessionController::start`] fails.
    pub(crate) fn try_begin_update_install(&self) -> Result<(), UpdateInstallRefused> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.active.is_some() {
            return Err(UpdateInstallRefused);
        }
        guard.update_install_reserved = true;
        Ok(())
    }

    /// Releases an update-install reservation after a failed or cancelled install.
    pub(crate) fn release_update_install(&self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .update_install_reserved = false;
    }

    /// Signals the active session to stop, or returns `Ok(())` as a no-op when idle.
    pub(crate) fn stop(&self) {
        let stop_control = {
            let guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .active
                .as_ref()
                .map(|slot| Arc::clone(&slot.stop_control))
        };
        if let Some(control) = stop_control {
            control.request_stop();
        }
    }

    /// Stops any active session and joins its background thread (plus any finished threads)
    /// before returning.
    pub(crate) fn shutdown(&self) {
        let (active_slot, mut finished) = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let active = guard.active.take();
            let done = std::mem::take(&mut guard.finished_handles);
            (active, done)
        };
        if let Some(slot) = active_slot {
            slot.stop_control.request_stop();
            finished.push(slot.handle);
        }
        for handle in finished {
            drop(handle.join());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Barrier, Condvar, mpsc};
    use std::time::Duration;

    use voice_core::TurnId;

    use super::*;

    #[derive(Default)]
    struct RecordingEmitter {
        states: Mutex<Vec<VoiceStatePayload>>,
        levels: Mutex<Vec<VoiceLevelPayload>>,
        phrases: Mutex<Vec<VoicePhrasePayload>>,
        mcp_unavailable: Mutex<Vec<VoiceMcpUnavailablePayload>>,
        ended: Mutex<Vec<VoiceEndedPayload>>,
        ended_tx: Mutex<Option<mpsc::Sender<VoiceEndedPayload>>>,
    }

    impl RecordingEmitter {
        fn with_ended_channel() -> (Arc<Self>, mpsc::Receiver<VoiceEndedPayload>) {
            let (tx, rx) = mpsc::channel();
            let emitter = Arc::new(Self {
                ended_tx: Mutex::new(Some(tx)),
                ..Self::default()
            });
            (emitter, rx)
        }
    }

    #[test]
    fn mcp_warning_emits_only_configured_failed_names() {
        let emitter = Arc::new(RecordingEmitter::default());
        let observer = BridgeObserver::new(emitter.clone());
        let healthy = McpConnectReport::Connected {
            name: "healthy".to_owned(),
            tools: vec![],
            protocol_version: String::new(),
            server_name: None,
            server_version: None,
            auth: "none",
            connect_ms: 1,
        };
        let failed = |name: &str| McpConnectReport::Failed {
            name: name.to_owned(),
            error: "https://example.invalid/mcp bearer-secret response body".to_owned(),
            error_kind: "http_status",
            http_status: Some(405),
            auth: "bearer",
            connect_ms: 2,
        };

        observer.on_mcp_reports(&[]);
        observer.on_mcp_reports(std::slice::from_ref(&healthy));
        observer.on_mcp_reports(&[failed("tutor")]);
        observer.on_mcp_reports(&[healthy, failed("dictionary"), failed("tutor+v2")]);
        observer.on_mcp_reports(&[failed(" "), failed("<em>label</em>")]);
        assert_eq!(
            serde_json::to_value(&*emitter.mcp_unavailable.lock().expect("MCP warnings mutex"))
                .expect("serialize warnings"),
            serde_json::json!([
                {"servers": ["tutor"]},
                {"servers": ["dictionary", "tutor+v2"]},
                {"servers": [" ", "<em>label</em>"]}
            ])
        );
    }

    #[test]
    fn timed_word_offsets_use_utf16_and_validate_utf8_ranges() {
        let text = "a😀駅";
        assert_eq!(
            word_offsets(text, 1..5),
            Some(VoiceWordPayload { start: 1, end: 3 })
        );
        assert_eq!(
            word_offsets(text, 5..8),
            Some(VoiceWordPayload { start: 3, end: 4 })
        );
        assert_eq!(word_offsets(text, 2..5), None);
        assert_eq!(word_offsets(text, 5..9), None);
        assert_eq!(word_offsets(text, 5..5), None);
    }

    #[test]
    fn forwards_phrase_fields_once() {
        let emitter = Arc::new(RecordingEmitter::default());
        let observer = BridgeObserver::new(emitter.clone());
        for starts_sentence in [true, false] {
            observer.forward_phrase("Hello", starts_sentence);
            let mut phrases = emitter.phrases.lock().expect("phrases mutex");
            assert_eq!(
                phrases.as_slice(),
                [VoicePhrasePayload {
                    text: "Hello".to_owned(),
                    starts_sentence,
                    words: None,
                }]
            );
            phrases.clear();
        }
    }

    #[test]
    fn forwards_readings_for_japanese_and_mixed_phrases() {
        let emitter = Arc::new(RecordingEmitter::default());
        let observer = BridgeObserver::new(emitter.clone());
        for text in ["覚えます。", "Say 覚えます。"] {
            observer.forward_phrase(text, true);
            let phrase = emitter
                .phrases
                .lock()
                .expect("phrases mutex")
                .pop()
                .expect("phrase");
            let words = phrase.words.expect("Japanese words");
            let parts: Vec<_> = words.into_iter().flat_map(|word| word.parts).collect();
            assert_eq!(
                parts
                    .iter()
                    .map(|part| part.text.as_str())
                    .collect::<String>(),
                text
            );
            assert_eq!(
                parts
                    .iter()
                    .filter_map(|part| part
                        .reading
                        .as_ref()
                        .map(|reading| (part.text.as_str(), reading.as_str())))
                    .collect::<Vec<_>>(),
                [("覚", "おぼ")]
            );
        }
    }

    #[test]
    fn missing_dictionary_leaves_japanese_phrase_unannotated() {
        assert!(phrase_words("覚えます", |_| Err("dictionary unavailable".into())).is_none());
        assert!(phrase_words("Hello", |_| panic!("English skips the dictionary")).is_none());
    }

    #[test]
    fn phrase_has_exact_wire_keys() {
        let payload = VoicePhrasePayload {
            text: "Hello".to_owned(),
            starts_sentence: true,
            words: None,
        };
        assert_eq!(
            serde_json::to_value(payload).expect("serialize phrase"),
            serde_json::json!({"text": "Hello", "starts_sentence": true})
        );
    }

    impl EventEmitter for RecordingEmitter {
        fn emit_mcp_unavailable(&self, payload: VoiceMcpUnavailablePayload) {
            self.mcp_unavailable
                .lock()
                .expect("MCP warnings mutex")
                .push(payload);
        }

        fn emit_phrase(&self, payload: VoicePhrasePayload) {
            self.phrases.lock().expect("phrases mutex").push(payload);
        }

        fn emit_state(&self, payload: VoiceStatePayload) {
            self.states.lock().expect("states mutex").push(payload);
        }

        fn emit_level(&self, payload: VoiceLevelPayload) {
            self.levels.lock().expect("levels mutex").push(payload);
        }

        fn emit_ended(&self, payload: VoiceEndedPayload) {
            self.ended
                .lock()
                .expect("ended mutex")
                .push(payload.clone());
            if let Some(tx) = self.ended_tx.lock().expect("ended_tx mutex").as_ref() {
                drop(tx.send(payload));
            }
        }
    }

    struct FlagStopper {
        stopped: Arc<(Mutex<bool>, Condvar)>,
        stop_calls: Arc<AtomicUsize>,
    }

    impl SessionStopper for FlagStopper {
        fn stop(&self) {
            let _: usize = self.stop_calls.fetch_add(1, Ordering::SeqCst);
            let (lock, cv) = &*self.stopped;
            let mut flag = lock.lock().expect("stopped mutex");
            *flag = true;
            cv.notify_all();
        }
    }

    struct WaitableSession {
        stopped: Arc<(Mutex<bool>, Condvar)>,
        stop_calls: Arc<AtomicUsize>,
        join_result: Result<(), String>,
        joined_flag: Arc<AtomicBool>,
    }

    impl RunningSession for WaitableSession {
        fn stopper(&self) -> Box<dyn SessionStopper> {
            Box::new(FlagStopper {
                stopped: Arc::clone(&self.stopped),
                stop_calls: Arc::clone(&self.stop_calls),
            })
        }

        fn join(self: Box<Self>) -> Result<(), String> {
            let (lock, cv) = &*self.stopped;
            let mut flag = lock.lock().expect("stopped mutex");
            while !*flag {
                flag = cv.wait(flag).expect("stopped condvar wait");
            }
            drop(flag);
            self.joined_flag.store(true, Ordering::SeqCst);
            self.join_result
        }
    }

    struct ScriptedStarter {
        starts: Arc<AtomicUsize>,
        started_tx: Mutex<Option<mpsc::Sender<CliArgs>>>,
        start_gate: Option<Arc<(Mutex<bool>, Condvar)>>,
        mode: StarterMode,
        stop_calls: Arc<AtomicUsize>,
        joined_flag: Arc<AtomicBool>,
    }

    enum StarterMode {
        WaitUntilStopped(Result<(), String>),
        ImmediateJoin(Result<(), String>),
        StartError(String),
    }

    impl ScriptedStarter {
        fn wait_until_stopped(
            join_result: Result<(), String>,
        ) -> (Arc<Self>, mpsc::Receiver<CliArgs>) {
            let (tx, rx) = mpsc::channel();
            let starter = Arc::new(Self {
                starts: Arc::new(AtomicUsize::new(0)),
                started_tx: Mutex::new(Some(tx)),
                start_gate: None,
                mode: StarterMode::WaitUntilStopped(join_result),
                stop_calls: Arc::new(AtomicUsize::new(0)),
                joined_flag: Arc::new(AtomicBool::new(false)),
            });
            (starter, rx)
        }

        fn immediate(join_result: Result<(), String>) -> Arc<Self> {
            Arc::new(Self {
                starts: Arc::new(AtomicUsize::new(0)),
                started_tx: Mutex::new(None),
                start_gate: None,
                mode: StarterMode::ImmediateJoin(join_result),
                stop_calls: Arc::new(AtomicUsize::new(0)),
                joined_flag: Arc::new(AtomicBool::new(false)),
            })
        }

        fn failing(message: &str) -> Arc<Self> {
            Arc::new(Self {
                starts: Arc::new(AtomicUsize::new(0)),
                started_tx: Mutex::new(None),
                start_gate: None,
                mode: StarterMode::StartError(message.to_owned()),
                stop_calls: Arc::new(AtomicUsize::new(0)),
                joined_flag: Arc::new(AtomicBool::new(false)),
            })
        }
    }

    impl SessionStarter for ScriptedStarter {
        fn start(
            &self,
            args: CliArgs,
            _provider: TalosProvider,
            _observer: Arc<BridgeObserver>,
        ) -> Result<Box<dyn RunningSession>, PortError> {
            let _: usize = self.starts.fetch_add(1, Ordering::SeqCst);
            if let Some(tx) = self.started_tx.lock().expect("started_tx mutex").as_ref() {
                drop(tx.send(args));
            }
            if let Some(ref gate) = self.start_gate {
                let (lock, cv) = &**gate;
                let mut open = lock.lock().expect("start_gate mutex");
                while !*open {
                    open = cv.wait(open).expect("start_gate wait");
                }
            }
            match &self.mode {
                StarterMode::WaitUntilStopped(res) => Ok(Box::new(WaitableSession {
                    stopped: Arc::new((Mutex::new(false), Condvar::new())),
                    stop_calls: Arc::clone(&self.stop_calls),
                    join_result: res.clone(),
                    joined_flag: Arc::clone(&self.joined_flag),
                })),
                StarterMode::ImmediateJoin(res) => Ok(Box::new(WaitableSession {
                    stopped: Arc::new((Mutex::new(true), Condvar::new())),
                    stop_calls: Arc::clone(&self.stop_calls),
                    join_result: res.clone(),
                    joined_flag: Arc::clone(&self.joined_flag),
                })),
                StarterMode::StartError(msg) => Err(PortError::Failed(msg.clone())),
            }
        }
    }

    #[test]
    fn maps_every_session_state_and_audio_level_source_exhaustively() {
        let turn_id = TurnId::new(7);
        let state_cases = [
            (SessionState::Idle, VoiceState::Idle, "idle"),
            (
                SessionState::UserSpeaking,
                VoiceState::Listening,
                "listening",
            ),
            (
                SessionState::Thinking { turn_id },
                VoiceState::Thinking,
                "thinking",
            ),
            (
                SessionState::WaitingOnBackground { turn_id },
                VoiceState::Thinking,
                "thinking",
            ),
            (
                SessionState::Speaking { turn_id },
                VoiceState::Speaking,
                "speaking",
            ),
        ];

        let emitter = Arc::new(RecordingEmitter::default());
        let observer_emitter: Arc<dyn EventEmitter> = Arc::<RecordingEmitter>::clone(&emitter);
        let observer = BridgeObserver::new(observer_emitter);

        for (engine_state, expected_state, expected_json) in state_cases {
            assert_eq!(
                map_session_state(engine_state),
                expected_state,
                "mapping for {engine_state:?}"
            );
            let payload = VoiceStatePayload {
                state: expected_state,
            };
            let encoded = serde_json::to_string(&payload).expect("serialize VoiceStatePayload");
            assert_eq!(
                encoded,
                format!("{{\"state\":\"{expected_json}\"}}"),
                "JSON payload for {engine_state:?}"
            );
            observer.on_transition(SessionState::Idle, engine_state, 42);
        }

        assert_eq!(
            emitter.states.lock().expect("states mutex").len(),
            state_cases.len(),
            "observer emitted every state transition"
        );

        let source_cases = [
            (AudioLevelSource::Mic, VoiceLevelSource::Mic, "mic"),
            (
                AudioLevelSource::Speaker,
                VoiceLevelSource::Speaker,
                "speaker",
            ),
        ];

        for (engine_source, expected_source, expected_json) in source_cases {
            assert_eq!(
                map_audio_level_source(engine_source),
                expected_source,
                "mapping for {engine_source:?}"
            );
            let payload = VoiceLevelPayload {
                source: expected_source,
                rms: 0.5,
            };
            let encoded = serde_json::to_string(&payload).expect("serialize VoiceLevelPayload");
            assert_eq!(
                encoded,
                format!("{{\"source\":\"{expected_json}\",\"rms\":0.5}}"),
                "JSON payload for {engine_source:?}"
            );
            observer.on_audio_level(engine_source, 0.5);
        }

        assert_eq!(
            emitter.levels.lock().expect("levels mutex").len(),
            source_cases.len(),
            "observer emitted every audio level source"
        );
    }

    #[test]
    fn enforces_single_active_session_and_stop_when_idle_is_noop() {
        let (starter, started_rx) = ScriptedStarter::wait_until_stopped(Ok(()));
        let controller = SessionController::with_starter(starter.clone());

        // Stopping while idle must be a safe no-op.
        controller.stop();
        assert_eq!(
            starter.stop_calls.load(Ordering::SeqCst),
            0,
            "idle stop must not touch any stopper"
        );

        let (emitter, ended_rx) = RecordingEmitter::with_ended_channel();
        let first_emitter: Arc<dyn EventEmitter> = Arc::<RecordingEmitter>::clone(&emitter);
        controller
            .start(CliArgs::default(), first_emitter)
            .expect("first start succeeds");
        drop(
            started_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("first session started"),
        );

        let second_emitter: Arc<dyn EventEmitter> = Arc::<RecordingEmitter>::clone(&emitter);
        let err = controller
            .start(CliArgs::default(), second_emitter)
            .expect_err("second start while active must fail");
        assert!(
            err.contains("already active"),
            "second start error should explain single-session guard: {err}"
        );
        assert_eq!(
            starter.starts.load(Ordering::SeqCst),
            1,
            "second start must not launch another session"
        );

        controller.stop();
        let ended = ended_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("ended event emitted after stop");
        assert_eq!(
            ended,
            VoiceEndedPayload {
                reason: None,
                error: None
            },
            "clean stop emits voice://ended with null error"
        );
        assert_eq!(
            starter.stop_calls.load(Ordering::SeqCst),
            1,
            "stop invoked the active session stopper"
        );
    }

    #[test]
    fn emits_ended_on_start_failure_normal_completion_and_join_error() {
        let fail_controller = SessionController::with_starter(ScriptedStarter::failing("no mic"));
        let (fail_emitter, fail_rx) = RecordingEmitter::with_ended_channel();
        fail_controller
            .start(CliArgs::default(), fail_emitter)
            .expect("spawning failing starter succeeds");
        let fail_ended = fail_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("ended event on start failure");
        assert_eq!(
            fail_ended,
            VoiceEndedPayload {
                reason: None,
                error: Some("port operation failed: no mic".to_owned()),
            },
            "start failure emits voice://ended with error message"
        );
        fail_controller.shutdown();

        let ok_controller = SessionController::with_starter(ScriptedStarter::immediate(Ok(())));
        let (ok_emitter, ok_rx) = RecordingEmitter::with_ended_channel();
        ok_controller
            .start(CliArgs::default(), ok_emitter)
            .expect("spawning immediate ok session succeeds");
        let ok_ended = ok_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("ended event on completion");
        assert_eq!(
            ok_ended,
            VoiceEndedPayload {
                reason: None,
                error: None
            },
            "normal completion emits voice://ended with null error"
        );
        ok_controller.shutdown();

        let err_controller =
            SessionController::with_starter(ScriptedStarter::immediate(Err("boom".to_owned())));
        let (err_emitter, err_rx) = RecordingEmitter::with_ended_channel();
        err_controller
            .start(CliArgs::default(), err_emitter)
            .expect("spawning immediate err session succeeds");
        let err_ended = err_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("ended event on join error");
        assert_eq!(
            err_ended,
            VoiceEndedPayload {
                reason: None,
                error: Some("boom".to_owned()),
            },
            "join error emits voice://ended with error message"
        );
        err_controller.shutdown();
    }

    fn states_of(emitter: &RecordingEmitter) -> Vec<VoiceState> {
        emitter
            .states
            .lock()
            .expect("states mutex")
            .iter()
            .map(|payload| payload.state)
            .collect()
    }

    #[test]
    fn starting_is_emitted_while_startup_blocks_and_idle_only_after_it_returns() {
        let (started_tx, started_rx) = mpsc::channel();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let starter = Arc::new(ScriptedStarter {
            starts: Arc::new(AtomicUsize::new(0)),
            started_tx: Mutex::new(Some(started_tx)),
            start_gate: Some(Arc::clone(&gate)),
            mode: StarterMode::ImmediateJoin(Ok(())),
            stop_calls: Arc::new(AtomicUsize::new(0)),
            joined_flag: Arc::new(AtomicBool::new(false)),
        });
        let controller = SessionController::with_starter(starter);
        let (emitter, ended_rx) = RecordingEmitter::with_ended_channel();

        controller
            .start(CliArgs::default(), emitter.clone())
            .expect("start succeeds");
        drop(
            started_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("starter entered"),
        );
        assert_eq!(
            states_of(&emitter),
            vec![VoiceState::Starting],
            "only starting is emitted while startup is blocked"
        );

        {
            let (lock, cv) = &*gate;
            *lock.lock().expect("gate mutex") = true;
            cv.notify_all();
        }
        drop(
            ended_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("session ended"),
        );
        assert_eq!(
            states_of(&emitter),
            vec![VoiceState::Starting, VoiceState::Idle],
            "idle follows once the starter returns"
        );
        controller.shutdown();
    }

    #[test]
    fn failed_startup_emits_starting_without_idle_and_ends_with_the_error() {
        let controller = SessionController::with_starter(ScriptedStarter::failing("mic denied"));
        let (emitter, ended_rx) = RecordingEmitter::with_ended_channel();

        controller
            .start(CliArgs::default(), emitter.clone())
            .expect("start succeeds");
        let ended = ended_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("ended event");
        assert_eq!(
            ended,
            VoiceEndedPayload {
                reason: None,
                error: Some("port operation failed: mic denied".to_owned())
            }
        );
        assert_eq!(states_of(&emitter), vec![VoiceState::Starting]);
        controller.shutdown();
    }

    #[test]
    fn stop_during_startup_stops_session_once_attached() {
        let (started_tx, started_rx) = mpsc::channel();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let starter = Arc::new(ScriptedStarter {
            starts: Arc::new(AtomicUsize::new(0)),
            started_tx: Mutex::new(Some(started_tx)),
            start_gate: Some(Arc::clone(&gate)),
            mode: StarterMode::WaitUntilStopped(Ok(())),
            stop_calls: Arc::new(AtomicUsize::new(0)),
            joined_flag: Arc::new(AtomicBool::new(false)),
        });
        let controller = SessionController::with_starter(starter.clone());
        let (emitter, ended_rx) = RecordingEmitter::with_ended_channel();

        controller
            .start(CliArgs::default(), emitter)
            .expect("start succeeds");
        drop(
            started_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("starter entered"),
        );

        // Request stop before starter returns the RunningSession.
        controller.stop();

        {
            let (lock, cv) = &*gate;
            let mut open = lock.lock().expect("gate mutex");
            *open = true;
            cv.notify_all();
        }

        let ended = ended_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("ended event after delayed stop");
        assert_eq!(
            ended,
            VoiceEndedPayload {
                reason: None,
                error: None
            },
            "delayed stop still cleanly ends the session"
        );
        assert_eq!(
            starter.stop_calls.load(Ordering::SeqCst),
            1,
            "pending stop must fire immediately when stopper attaches"
        );
        controller.shutdown();
    }

    #[test]
    fn shutdown_stops_and_joins_active_session_before_returning() {
        let (starter, started_rx) = ScriptedStarter::wait_until_stopped(Ok(()));
        let controller = SessionController::with_starter(starter.clone());
        let (emitter, _ended_rx) = RecordingEmitter::with_ended_channel();

        controller
            .start(CliArgs::default(), emitter)
            .expect("start succeeds");
        drop(
            started_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("session running"),
        );

        assert!(
            !starter.joined_flag.load(Ordering::SeqCst),
            "session should still be running before shutdown"
        );

        controller.shutdown();

        assert_eq!(
            starter.stop_calls.load(Ordering::SeqCst),
            1,
            "shutdown must request stop"
        );
        assert!(
            starter.joined_flag.load(Ordering::SeqCst),
            "shutdown must join the running session before returning"
        );
    }

    #[test]
    fn update_install_is_refused_while_a_session_is_active_until_its_thread_finishes() {
        let (started_tx, started_rx) = mpsc::channel();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let starter = Arc::new(ScriptedStarter {
            starts: Arc::new(AtomicUsize::new(0)),
            started_tx: Mutex::new(Some(started_tx)),
            start_gate: Some(Arc::clone(&gate)),
            mode: StarterMode::WaitUntilStopped(Ok(())),
            stop_calls: Arc::new(AtomicUsize::new(0)),
            joined_flag: Arc::new(AtomicBool::new(false)),
        });
        let controller = SessionController::with_starter(starter);
        let (emitter, ended_rx) = RecordingEmitter::with_ended_channel();

        assert_eq!(
            controller.try_begin_update_install(),
            Ok(()),
            "an idle controller grants the reservation"
        );
        controller.release_update_install();

        controller
            .start(CliArgs::default(), emitter)
            .expect("start succeeds");
        drop(
            started_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("starter entered"),
        );
        assert_eq!(
            controller.try_begin_update_install(),
            Err(UpdateInstallRefused),
            "a running session refuses the install"
        );

        // stop() has been requested but the session thread has not finished (it is held in the
        // starter), which is the window where the UI has already returned to Setup.
        controller.stop();
        assert_eq!(
            controller.try_begin_update_install(),
            Err(UpdateInstallRefused),
            "a stopped but unfinished session still refuses the install"
        );

        {
            let (lock, cv) = &*gate;
            *lock.lock().expect("gate mutex") = true;
            cv.notify_all();
        }
        drop(
            ended_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("session ended"),
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while controller.try_begin_update_install().is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "the install is granted once the session thread has finished"
            );
            thread::sleep(Duration::from_millis(5));
        }
        controller.release_update_install();
        controller.shutdown();
    }

    #[test]
    fn start_fails_while_an_update_install_reservation_is_held() {
        let starter = ScriptedStarter::immediate(Ok(()));
        let controller = SessionController::with_starter(starter.clone());
        let (emitter, ended_rx) = RecordingEmitter::with_ended_channel();

        controller
            .try_begin_update_install()
            .expect("idle controller grants the reservation");
        let err = controller
            .start(CliArgs::default(), emitter.clone())
            .expect_err("start must fail while the reservation is held");
        assert!(
            err.contains("update"),
            "the error explains the update install: {err}"
        );
        assert_eq!(
            starter.starts.load(Ordering::SeqCst),
            0,
            "a refused start never reaches the starter"
        );

        controller.release_update_install();
        controller
            .start(CliArgs::default(), emitter)
            .expect("start succeeds once the reservation is released");
        drop(
            ended_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("session ended"),
        );
        controller.shutdown();
    }

    struct BarrierStarter {
        barrier: Arc<Barrier>,
        stop_calls: Arc<AtomicUsize>,
        joined_flag: Arc<AtomicBool>,
    }

    impl SessionStarter for BarrierStarter {
        fn start(
            &self,
            _args: CliArgs,
            _provider: TalosProvider,
            _observer: Arc<BridgeObserver>,
        ) -> Result<Box<dyn RunningSession>, PortError> {
            let _: std::sync::BarrierWaitResult = self.barrier.wait();
            Ok(Box::new(WaitableSession {
                stopped: Arc::new((Mutex::new(false), Condvar::new())),
                stop_calls: Arc::clone(&self.stop_calls),
                join_result: Ok(()),
                joined_flag: Arc::clone(&self.joined_flag),
            }))
        }
    }

    #[test]
    fn stop_control_install_and_request_handoff_never_misses_stop() {
        for iteration in 0..200 {
            let control = Arc::new(StopControl::new());
            let barrier = Arc::new(Barrier::new(2));
            let stopped = Arc::new((Mutex::new(false), Condvar::new()));
            let stop_calls = Arc::new(AtomicUsize::new(0));

            let worker_control = Arc::clone(&control);
            let worker_barrier = Arc::clone(&barrier);
            let worker_stopped = Arc::clone(&stopped);
            let worker_calls = Arc::clone(&stop_calls);
            let installer = thread::spawn(move || {
                let handle: Box<dyn SessionStopper> = Box::new(FlagStopper {
                    stopped: worker_stopped,
                    stop_calls: worker_calls,
                });
                let _: std::sync::BarrierWaitResult = worker_barrier.wait();
                worker_control.install_stopper(handle);
            });

            let _: std::sync::BarrierWaitResult = barrier.wait();
            control.request_stop();
            installer.join().expect("installer thread joins");

            assert!(
                stop_calls.load(Ordering::SeqCst) >= 1,
                "iteration {iteration}: StopControl handoff dropped request_stop"
            );
        }
    }

    #[test]
    fn stop_racing_stopper_installation_always_signals_and_emits_ended() {
        for iteration in 0..50 {
            let barrier = Arc::new(Barrier::new(2));
            let stop_calls = Arc::new(AtomicUsize::new(0));
            let joined_flag = Arc::new(AtomicBool::new(false));
            let starter: Arc<dyn SessionStarter> = Arc::new(BarrierStarter {
                barrier: Arc::clone(&barrier),
                stop_calls: Arc::clone(&stop_calls),
                joined_flag,
            });
            let controller = SessionController::with_starter(starter);
            let (emitter, ended_rx) = RecordingEmitter::with_ended_channel();

            controller
                .start(CliArgs::default(), emitter)
                .expect("start succeeds");
            let _: std::sync::BarrierWaitResult = barrier.wait();
            controller.stop();

            let ended = ended_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap_or_else(|err| panic!("iteration {iteration}: stop race hung: {err}"));
            assert_eq!(
                ended,
                VoiceEndedPayload {
                    reason: None,
                    error: None
                },
                "iteration {iteration}: stop race emits clean voice://ended"
            );
            assert!(
                stop_calls.load(Ordering::SeqCst) >= 1,
                "iteration {iteration}: stop race must invoke stopper"
            );
            controller.shutdown();
        }
    }

    #[test]
    fn shutdown_racing_stopper_installation_always_stops_and_joins() {
        for iteration in 0..50 {
            let barrier = Arc::new(Barrier::new(2));
            let stop_calls = Arc::new(AtomicUsize::new(0));
            let joined_flag = Arc::new(AtomicBool::new(false));
            let starter: Arc<dyn SessionStarter> = Arc::new(BarrierStarter {
                barrier: Arc::clone(&barrier),
                stop_calls: Arc::clone(&stop_calls),
                joined_flag: Arc::clone(&joined_flag),
            });
            let controller = Arc::new(SessionController::with_starter(starter));
            let (emitter, _ended_rx) = RecordingEmitter::with_ended_channel();

            controller
                .start(CliArgs::default(), emitter)
                .expect("start succeeds");

            let (done_tx, done_rx) = mpsc::channel();
            let shutdown_controller = Arc::clone(&controller);
            let shutdown_thread = thread::spawn(move || {
                let _: std::sync::BarrierWaitResult = barrier.wait();
                shutdown_controller.shutdown();
                if done_tx.send(()).is_err() {
                    // Test receiver already timed out and dropped.
                }
            });

            done_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap_or_else(|err| panic!("iteration {iteration}: shutdown race hung: {err}"));
            shutdown_thread.join().expect("shutdown thread joins");

            assert!(
                stop_calls.load(Ordering::SeqCst) >= 1,
                "iteration {iteration}: shutdown race must invoke stopper"
            );
            assert!(
                joined_flag.load(Ordering::SeqCst),
                "iteration {iteration}: shutdown race must join session before returning"
            );
        }
    }
}
