//! Local Metal ASR adapter implementing [`voice_core::ports::TranscriberPort`].

use std::fmt;
use std::path::Path;

use scriber_core::ports::{
    PortError as ScriberPortError, TranscribeHint, Transcriber as ScriberTranscriber,
};
use scriber_core::speech::SpeechModel;
use scriber_core::transcript::{is_silent, kept_transcription, trim_trailing_silence};
use scriber_engine::{DeviceSelection, SpeechRuntime};
use voice_core::ports::{PortError, TranscriberPort};
use voice_core::{Language, TurnId};

/// Required mono PCM sample rate in hertz for every recognizer (`16_000` Hz).
pub const SPEECH_SAMPLE_RATE_HZ: u32 = 16_000;

/// Streaming-ready local ASR adapter over a `scriber_core::ports::Transcriber`
/// (backed in production by `scriber_engine::SpeechRuntime`).
pub struct SpeechTranscriber<T: ScriberTranscriber = SpeechRuntime> {
    runtime: T,
    hint: TranscribeHint,
    pair: Option<LanguagePair<T>>,
}

/// The two input languages of a session, and how to change what its runtime transcribes.
struct LanguagePair<T> {
    first: Language,
    second: Language,
    /// Fixes the runtime to a language, or with `None` returns it to detection.
    set_language: fn(&mut T, Option<Language>),
}

impl<T> LanguagePair<T> {
    /// Whether `text` is something a speaker of either language could have said.
    fn accepts(&self, text: &str) -> bool {
        !text.is_empty()
            && text
                .chars()
                .all(|ch| self.first.is_written_with(ch) || self.second.is_written_with(ch))
    }

    /// The pair's one language not written in Latin letters, when the other one is and `text`,
    /// the detected result, holds none of its letters.
    fn unheard_in(&self, text: &str) -> Option<Language> {
        let other = match (writes_latin(self.first), writes_latin(self.second)) {
            (true, false) => self.second,
            (false, true) => self.first,
            _ => return None,
        };
        (!text.chars().any(|ch| is_letter_only_of(other, ch))).then_some(other)
    }
}

const fn writes_latin(language: Language) -> bool {
    match language {
        Language::English
        | Language::German
        | Language::French
        | Language::Spanish
        | Language::Italian
        | Language::Portuguese => true,
        Language::Chinese | Language::Japanese | Language::Korean | Language::Russian => false,
    }
}

/// Whether `ch` is a letter of `language`, which is not written in Latin letters.
fn is_letter_only_of(language: Language, ch: char) -> bool {
    // Every language is written with non-letters and Latin letters, so English rules out both.
    language.is_written_with(ch) && !Language::English.is_written_with(ch)
}

/// The words of `text` in lower case without punctuation. Each letter of `other` is a word of its
/// own, because such text need not put spaces between words.
fn words(text: &str, other: Language) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    for ch in text.chars().chain([' ']) {
        let own = is_letter_only_of(other, ch);
        if !own && ch.is_alphanumeric() {
            word.extend(ch.to_lowercase());
        } else if !own && matches!(ch, '\'' | '’') && !word.is_empty() {
            word.push('\'');
        } else {
            let ended = word.trim_end_matches('\'');
            if !ended.is_empty() {
                words.push(ended.to_owned());
            }
            word.clear();
            if own {
                words.push(ch.to_string());
            }
        }
    }
    words
}

/// Whether `retried` starts with at least two of the words `detected` starts with, and what
/// follows the shared words holds at least two letters of `other`.
fn goes_on_in(detected: &str, retried: &str, other: Language) -> bool {
    let (detected, retried) = (words(detected, other), words(retried, other));
    let shared = detected
        .iter()
        .zip(&retried)
        .take_while(|(a, b)| a == b)
        .count();
    let letters = retried
        .iter()
        .skip(shared)
        .flat_map(|word| word.chars())
        .filter(|&ch| is_letter_only_of(other, ch))
        .count();
    shared >= 2 && letters >= 2
}

impl<T: ScriberTranscriber> fmt::Debug for SpeechTranscriber<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpeechTranscriber")
            .field("model", &self.runtime.active_model())
            .field("loaded", &self.runtime.is_loaded())
            .field("hint_terms", &self.hint.terms.len())
            .finish_non_exhaustive()
    }
}

impl SpeechTranscriber<SpeechRuntime> {
    /// Constructs an adapter for speech in `language` over the model
    /// [`recognizer_for`](super::models::recognizer_for) picks, pointing at `model_path` on
    /// `device`, without loading it into memory yet (call [`Self::warm`] or [`Self::load_warmed`]
    /// before transcribing).
    ///
    /// With a `second_language`, the model detects which language it hears. A result that is empty,
    /// or holds a letter neither language is written with, is transcribed once more as
    /// `second_language`.
    ///
    /// When one of the two languages is written in Latin letters and the other is not, a result
    /// with no letter of the other is also transcribed once more as that language. The new result
    /// is used only if it starts with the same words as the detected one, at least two of them,
    /// and goes on with at least two letters of that language. Otherwise, or if the second try
    /// fails, the detected result is kept. This was measured with English and Japanese.
    #[must_use]
    pub fn open(
        model_path: impl AsRef<Path>,
        language: Language,
        second_language: Option<Language>,
        device: Option<DeviceSelection>,
    ) -> Self {
        Self::new(super::native::open_speech_runtime(
            model_path.as_ref(),
            language,
            second_language,
            device,
        ))
        .with_pair(language, second_language)
    }

    /// [`Self::open`] followed by a synchronous warm-up, so [`TranscriberPort::transcribe`] uses
    /// the resident model via `transcribe_loaded`.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Unavailable`] if the model file is missing or cannot be loaded.
    pub fn load_warmed(
        model_path: impl AsRef<Path>,
        language: Language,
        second_language: Option<Language>,
        device: Option<DeviceSelection>,
    ) -> Result<Self, PortError> {
        let runtime = super::native::load_warmed_speech_runtime(
            model_path.as_ref(),
            language,
            second_language,
            device,
        )?;
        Ok(Self::new(runtime).with_pair(language, second_language))
    }

    fn with_pair(mut self, first: Language, second_language: Option<Language>) -> Self {
        self.pair = second_language.map(|second| LanguagePair {
            first,
            second,
            set_language: super::native::set_speech_language,
        });
        self
    }
}

impl<T: ScriberTranscriber> SpeechTranscriber<T> {
    /// Wraps any `scriber_core::ports::Transcriber` implementation (used directly by tests).
    #[must_use]
    pub const fn new(runtime: T) -> Self {
        Self {
            runtime,
            hint: TranscribeHint {
                terms: Vec::new(),
                prompt: None,
                context: None,
            },
            pair: None,
        }
    }

    /// Configures budgeted ASR vocabulary hinting from custom `terms`.
    ///
    /// Terms are normalized, case-insensitively deduplicated, and capped to the active model's
    /// `vocab_max_terms` budget (none for a model that takes no term list) via
    /// [`scriber_core::assemble_transcribe_hint`], leaving `prompt` and `context` `None`.
    #[must_use]
    pub fn with_vocabulary(mut self, terms: &[String]) -> Self {
        let normalized = crate::vocab::normalize_vocabulary_terms(terms);
        let budgets = self.runtime.active_model().spec().hint_budgets();
        self.hint = scriber_core::assemble_transcribe_hint(&[], &normalized, &[], budgets);
        self
    }

    /// Returns the budgeted [`TranscribeHint`] forwarded to `transcribe_loaded`.
    #[must_use]
    pub const fn transcribe_hint(&self) -> &TranscribeHint {
        &self.hint
    }

    /// Returns the targeted [`SpeechModel`].
    #[must_use]
    pub fn active_model(&self) -> SpeechModel {
        self.runtime.active_model()
    }

    /// Returns the expected model file path when the model is missing on disk, or `None`.
    #[must_use]
    pub fn missing_model(&self) -> Option<String> {
        self.runtime.missing_model()
    }

    /// Returns `true` when the native model context is currently resident in memory.
    #[must_use]
    pub fn is_loaded(&self) -> bool {
        self.runtime.is_loaded()
    }

    /// Loads and warms the resident model context synchronously.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Unavailable`] if loading fails or the runtime was terminally unloaded.
    pub fn warm(&self) -> Result<(), PortError> {
        self.runtime
            .warm()
            .map_err(|err| PortError::Unavailable(err.to_string()))
    }

    /// Reversibly releases the resident model context, returning `true` if a model was freed.
    #[must_use]
    pub fn release(&self) -> bool {
        self.runtime.release()
    }

    /// Terminally unloads the resident model context, returning `true` if a model was freed.
    #[must_use]
    pub fn unload(&self) -> bool {
        self.runtime.unload()
    }

    /// Transcribes `samples` once, returning the text worth keeping, or `""`.
    fn transcribe_kept(&self, samples: &[f32]) -> Result<String, PortError> {
        let transcription = self
            .runtime
            .transcribe_loaded(samples, &self.hint)
            .map_err(|err| map_transcribe_error(&self.runtime, err))?;
        Ok(kept_transcription(samples, &transcription).unwrap_or_default())
    }

    /// Transcribes `samples` with the runtime fixed to `language`, then returns it to detection.
    fn transcribe_as(
        &mut self,
        language: Language,
        set_language: fn(&mut T, Option<Language>),
        samples: &[f32],
    ) -> Result<String, PortError> {
        set_language(&mut self.runtime, Some(language));
        let text = self.transcribe_kept(samples);
        set_language(&mut self.runtime, None);
        text
    }
}

fn map_transcribe_error<T: ScriberTranscriber>(runtime: &T, err: ScriberPortError) -> PortError {
    let lower = err.0.to_ascii_lowercase();
    if !runtime.is_loaded() || lower.contains("not loaded") || lower.contains("shut down") {
        PortError::Unavailable(err.0)
    } else {
        PortError::Failed(err.0)
    }
}

impl<T: ScriberTranscriber> TranscriberPort for SpeechTranscriber<T> {
    fn transcribe(
        &mut self,
        _turn_id: TurnId,
        pcm: &[f32],
        sample_rate_hz: u32,
    ) -> Result<String, PortError> {
        if sample_rate_hz != SPEECH_SAMPLE_RATE_HZ {
            return Err(PortError::Failed(format!(
                "unsupported ASR sample rate {sample_rate_hz} Hz: expected {SPEECH_SAMPLE_RATE_HZ} Hz"
            )));
        }
        if is_silent(pcm) {
            return Ok(String::new());
        }
        let trimmed = trim_trailing_silence(pcm);
        if trimmed.is_empty() {
            return Ok(String::new());
        }
        let text = self.transcribe_kept(trimmed)?;
        let Some(pair) = &self.pair else {
            return Ok(text);
        };
        let set_language = pair.set_language;
        if !pair.accepts(&text) {
            let second = pair.second;
            return self.transcribe_as(second, set_language, trimmed);
        }
        let Some(other) = pair.unheard_in(&text) else {
            return Ok(text);
        };
        match self.transcribe_as(other, set_language, trimmed) {
            Ok(retried) if goes_on_in(&text, &retried, other) => Ok(retried),
            _ => Ok(text),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};

    use scriber_core::ports::{Phrase, Transcription};
    use scriber_core::transcript::{SILENCE_WINDOW, TRAILING_PADDING};

    use super::*;

    struct FakeScriberTranscriber {
        model: SpeechModel,
        missing_path: Option<String>,
        loaded: AtomicBool,
        terminated: AtomicBool,
        warm_result: Result<(), String>,
        replies: RefCell<VecDeque<Result<Transcription, ScriberPortError>>>,
        recorded_calls: RefCell<Vec<(usize, TranscribeHint)>>,
        recorded_samples: RefCell<Vec<Vec<f32>>>,
        /// The fixed language in force, or `None` while detecting.
        language: Option<Language>,
        recorded_languages: RefCell<Vec<Option<Language>>>,
        switches: Vec<Option<Language>>,
    }

    impl FakeScriberTranscriber {
        fn loaded() -> Self {
            Self {
                model: SpeechModel::ParakeetTdt06bV3,
                missing_path: None,
                loaded: AtomicBool::new(true),
                terminated: AtomicBool::new(false),
                warm_result: Ok(()),
                replies: RefCell::new(VecDeque::new()),
                recorded_calls: RefCell::new(Vec::new()),
                recorded_samples: RefCell::new(Vec::new()),
                language: None,
                recorded_languages: RefCell::new(Vec::new()),
                switches: Vec::new(),
            }
        }

        fn unloaded() -> Self {
            let fake = Self::loaded();
            fake.loaded.store(false, Ordering::Release);
            fake
        }

        fn push_reply(&self, reply: Result<Transcription, ScriberPortError>) {
            self.replies.borrow_mut().push_back(reply);
        }
    }

    impl ScriberTranscriber for FakeScriberTranscriber {
        fn active_model(&self) -> SpeechModel {
            self.model
        }

        fn missing_model(&self) -> Option<String> {
            self.missing_path.clone()
        }

        fn is_loaded(&self) -> bool {
            self.loaded.load(Ordering::Acquire)
        }

        fn warm(&self) -> Result<(), ScriberPortError> {
            if self.terminated.load(Ordering::Acquire) {
                return Err(ScriberPortError("the engine has shut down".to_owned()));
            }
            if let Err(ref msg) = self.warm_result {
                return Err(ScriberPortError(msg.clone()));
            }
            self.loaded.store(true, Ordering::Release);
            Ok(())
        }

        fn transcribe(
            &self,
            samples: &[f32],
            hint: &TranscribeHint,
        ) -> Result<Transcription, ScriberPortError> {
            self.warm()?;
            self.transcribe_loaded(samples, hint)
        }

        fn transcribe_loaded(
            &self,
            samples: &[f32],
            hint: &TranscribeHint,
        ) -> Result<Transcription, ScriberPortError> {
            self.recorded_calls
                .borrow_mut()
                .push((samples.len(), hint.clone()));
            self.recorded_samples.borrow_mut().push(samples.to_vec());
            self.recorded_languages.borrow_mut().push(self.language);
            if self.terminated.load(Ordering::Acquire) {
                return Err(ScriberPortError("the engine has shut down".to_owned()));
            }
            if !self.is_loaded() {
                return Err(ScriberPortError(
                    "The speech model is not loaded.".to_owned(),
                ));
            }
            self.replies
                .borrow_mut()
                .pop_front()
                .expect("scripted transcription reply available")
        }

        fn release(&self) -> bool {
            self.loaded.swap(false, Ordering::AcqRel)
        }

        fn unload(&self) -> bool {
            self.terminated.store(true, Ordering::Release);
            self.loaded.swap(false, Ordering::AcqRel)
        }
    }

    fn loud_samples(len: usize) -> Vec<f32> {
        vec![0.1; len]
    }

    #[test]
    fn rejects_non_16khz_sample_rates_without_calling_runtime() {
        let runtime = FakeScriberTranscriber::loaded();
        let mut asr = SpeechTranscriber::new(runtime);
        let turn_id = TurnId::new(1);
        let pcm = loud_samples(SILENCE_WINDOW);

        for rate in [0, 8_000, 48_000] {
            let err = asr
                .transcribe(turn_id, &pcm, rate)
                .expect_err("non-16 kHz sample rate must fail");
            assert!(
                matches!(err, PortError::Failed(ref msg) if msg.contains("16000")),
                "sample rate {rate} error maps to PortError::Failed: {err:?}"
            );
        }

        assert!(
            asr.runtime.recorded_calls.borrow().is_empty(),
            "invalid sample rate must short-circuit before transcribe_loaded"
        );
    }

    #[test]
    fn maps_unloaded_and_failed_runtime_errors_and_exposes_lifecycle() {
        let mut unloaded = FakeScriberTranscriber::unloaded();
        unloaded.missing_path = Some("/models/parakeet.gguf".to_owned());
        let mut asr = SpeechTranscriber::new(unloaded);

        assert_eq!(
            asr.active_model(),
            SpeechModel::ParakeetTdt06bV3,
            "active_model exposes ParakeetTdt06bV3"
        );
        assert_eq!(
            asr.missing_model().as_deref(),
            Some("/models/parakeet.gguf"),
            "missing_model delegates to runtime"
        );
        assert!(!asr.is_loaded(), "starts unloaded");

        let pcm = loud_samples(SILENCE_WINDOW);
        let unloaded_err = asr
            .transcribe(TurnId::new(2), &pcm, SPEECH_SAMPLE_RATE_HZ)
            .expect_err("unloaded runtime must fail");
        assert!(
            matches!(unloaded_err, PortError::Unavailable(_)),
            "unloaded error maps to PortError::Unavailable: {unloaded_err:?}"
        );

        asr.warm().expect("warm loads runtime");
        assert!(asr.is_loaded(), "warm sets loaded state");
        assert!(asr.release(), "release frees loaded runtime");
        assert!(!asr.release(), "second release returns false");
        assert!(!asr.is_loaded(), "release clears loaded state");

        asr.warm()
            .expect("warm succeeds again after reversible release");
        asr.runtime
            .push_reply(Err(ScriberPortError("metal decode failure".to_owned())));
        let decode_err = asr
            .transcribe(TurnId::new(3), &pcm, SPEECH_SAMPLE_RATE_HZ)
            .expect_err("loaded decode error must fail");
        assert_eq!(
            decode_err,
            PortError::Failed("metal decode failure".to_owned()),
            "loaded decode error maps to PortError::Failed"
        );

        assert!(asr.unload(), "unload frees resident runtime");
        assert!(!asr.unload(), "second unload returns false");
        let post_unload_warm = asr.warm().expect_err("warm after terminal unload fails");
        assert!(
            matches!(post_unload_warm, PortError::Unavailable(_)),
            "warm after unload returns PortError::Unavailable"
        );

        let mut bad_warm = FakeScriberTranscriber::unloaded();
        bad_warm.warm_result = Err("corrupt weights".to_owned());
        let bad_asr = SpeechTranscriber::new(bad_warm);
        assert_eq!(
            bad_asr.warm(),
            Err(PortError::Unavailable("corrupt weights".to_owned())),
            "warm failure maps to PortError::Unavailable"
        );
    }

    #[test]
    fn short_circuits_silent_audio_and_trims_trailing_silence() {
        let runtime = FakeScriberTranscriber::loaded();
        runtime.push_reply(Ok(Transcription::Untimed("Hello there.".to_owned())));
        let mut asr = SpeechTranscriber::new(runtime);
        let turn_id = TurnId::new(4);

        // Silent and sub-threshold audio never reaches transcribe_loaded.
        let silent = vec![0.0; 16_000];
        assert_eq!(
            asr.transcribe(turn_id, &silent, SPEECH_SAMPLE_RATE_HZ)
                .expect("silent audio succeeds"),
            "",
            "zero audio returns empty string"
        );
        let quiet_noise = vec![0.001; 16_000];
        assert_eq!(
            asr.transcribe(turn_id, &quiet_noise, SPEECH_SAMPLE_RATE_HZ)
                .expect("sub-threshold audio succeeds"),
            "",
            "sub-threshold noise returns empty string"
        );
        assert!(
            asr.runtime.recorded_calls.borrow().is_empty(),
            "silent utterances must not invoke transcribe_loaded"
        );

        // 1600 loud samples + 32000 silent samples -> trimmed to 1600 + TRAILING_PADDING.
        let mut pcm = loud_samples(SILENCE_WINDOW);
        pcm.extend(vec![0.0; 32_000]);
        let expected_trimmed_len = SILENCE_WINDOW + TRAILING_PADDING;

        let text = asr
            .transcribe(turn_id, &pcm, SPEECH_SAMPLE_RATE_HZ)
            .expect("trimmed utterance succeeds");
        assert_eq!(text, "Hello there.", "valid transcript preserved");
        assert_eq!(
            asr.runtime.recorded_calls.borrow().as_slice(),
            [(expected_trimmed_len, TranscribeHint::default())],
            "transcribe_loaded received trimmed audio and TranscribeHint::default()"
        );
    }

    #[test]
    fn filters_phantom_phrases_hallucinations_and_accepts_valid_utterances() {
        let runtime = FakeScriberTranscriber::loaded();
        // 1. Timed utterance with one real phrase + one trailing phantom phrase over silence.
        let mut pcm = loud_samples(SILENCE_WINDOW);
        pcm.extend(vec![0.0; TRAILING_PADDING]);
        runtime.push_reply(Ok(Transcription::Timed(vec![
            Phrase {
                text: "Hello world.".to_owned(),
                start: 0,
                end: SILENCE_WINDOW,
            },
            Phrase {
                text: " Thank you.".to_owned(),
                start: SILENCE_WINDOW,
                end: SILENCE_WINDOW + SILENCE_WINDOW,
            },
        ])));
        // 2. Single phantom phrase over silent span.
        runtime.push_reply(Ok(Transcription::Timed(vec![Phrase {
            text: "Ghost phrase".to_owned(),
            start: SILENCE_WINDOW,
            end: SILENCE_WINDOW + SILENCE_WINDOW,
        }])));
        // 3. Known hallucination on short segment (< 10 s), Untimed and Timed.
        runtime.push_reply(Ok(Transcription::Untimed("Thank you.".to_owned())));
        runtime.push_reply(Ok(Transcription::Timed(vec![Phrase {
            text: "Thanks for watching!".to_owned(),
            start: 0,
            end: SILENCE_WINDOW,
        }])));
        // 4. Punctuation-only noise output.
        runtime.push_reply(Ok(Transcription::Untimed(".".to_owned())));
        // 5. Clean valid Untimed utterance through &mut dyn TranscriberPort.
        runtime.push_reply(Ok(Transcription::Untimed("  Hello world.  ".to_owned())));

        let mut asr = SpeechTranscriber::new(runtime);
        let port: &mut dyn TranscriberPort = &mut asr;
        let turn_id = TurnId::new(5);

        assert_eq!(
            port.transcribe(turn_id, &pcm, SPEECH_SAMPLE_RATE_HZ)
                .expect("phantom trailing phrase filtered cleanly"),
            "Hello world.",
            "real leading phrase kept while phantom trailing phrase is dropped"
        );
        assert_eq!(
            port.transcribe(turn_id, &pcm, SPEECH_SAMPLE_RATE_HZ)
                .expect("single phantom phrase dropped"),
            "",
            "single trailing phantom phrase drops to empty string"
        );
        assert_eq!(
            port.transcribe(turn_id, &pcm, SPEECH_SAMPLE_RATE_HZ)
                .expect("untimed hallucination dropped"),
            "",
            "short untimed hallucination drops to empty string"
        );
        assert_eq!(
            port.transcribe(turn_id, &pcm, SPEECH_SAMPLE_RATE_HZ)
                .expect("timed hallucination dropped"),
            "",
            "short timed hallucination drops to empty string"
        );
        assert_eq!(
            port.transcribe(turn_id, &pcm, SPEECH_SAMPLE_RATE_HZ)
                .expect("punctuation-only transcript dropped"),
            "",
            "punctuation-only transcript drops to empty string"
        );
        assert_eq!(
            port.transcribe(turn_id, &pcm, SPEECH_SAMPLE_RATE_HZ)
                .expect("valid untimed utterance succeeds"),
            "Hello world.",
            "valid untimed utterance trims whitespace and succeeds"
        );
    }

    fn hint_received_by(model: SpeechModel) -> TranscribeHint {
        let mut fake = FakeScriberTranscriber::loaded();
        fake.model = model;
        fake.push_reply(Ok(Transcription::Untimed("Vortac".to_owned())));
        let terms = ["  Vort\0ac ".to_owned(), "vortac".to_owned()];
        let mut asr = SpeechTranscriber::new(fake).with_vocabulary(&terms);
        let text = asr.transcribe(
            TurnId::new(20),
            &loud_samples(SILENCE_WINDOW),
            SPEECH_SAMPLE_RATE_HZ,
        );
        assert_eq!(text, Ok("Vortac".to_owned()));
        let calls = asr.runtime.recorded_calls.borrow();
        calls[0].1.clone()
    }

    #[test]
    fn with_vocabulary_follows_the_active_models_hint_budgets() {
        assert_eq!(
            hint_received_by(SpeechModel::Qwen3Asr17b),
            TranscribeHint {
                terms: vec!["Vortac".to_owned()],
                prompt: None,
                context: None,
            }
        );
        assert_eq!(
            hint_received_by(SpeechModel::WhisperLargeV3Turbo).terms,
            Vec::<String>::new()
        );
    }

    #[test]
    fn with_vocabulary_empty_forwards_default_hint() {
        let mut empty_asr =
            SpeechTranscriber::new(FakeScriberTranscriber::loaded()).with_vocabulary(&[]);
        assert_eq!(
            empty_asr.transcribe_hint(),
            &TranscribeHint::default(),
            "empty vocabulary yields default empty TranscribeHint"
        );
        empty_asr
            .runtime
            .push_reply(Ok(Transcription::Untimed("plain".to_owned())));
        let pcm = loud_samples(SILENCE_WINDOW);
        let empty_text = empty_asr
            .transcribe(TurnId::new(10), &pcm, SPEECH_SAMPLE_RATE_HZ)
            .expect("empty vocab transcribe succeeds");
        assert_eq!(empty_text, "plain", "empty vocab transcript preserved");
        assert_eq!(
            empty_asr
                .runtime
                .recorded_calls
                .borrow()
                .first()
                .map(|(_, hint)| hint.clone()),
            Some(TranscribeHint::default()),
            "empty vocabulary forwards default TranscribeHint"
        );
    }

    #[test]
    fn with_vocabulary_normalizes_and_forwards_custom_hint_on_every_utterance() {
        let custom_terms = vec![
            "  Vort\0ac  ".to_owned(),
            "   ".to_owned(),
            "vortac".to_owned(),
            "Parakeet\n".to_owned(),
            "Kokoro".to_owned(),
        ];
        let mut custom_asr =
            SpeechTranscriber::new(FakeScriberTranscriber::loaded()).with_vocabulary(&custom_terms);
        let expected_custom = TranscribeHint {
            terms: vec![
                "Vortac".to_owned(),
                "Parakeet".to_owned(),
                "Kokoro".to_owned(),
            ],
            prompt: None,
            context: None,
        };
        assert_eq!(
            custom_asr.transcribe_hint(),
            &expected_custom,
            "normalized deduplicated terms populate hint with prompt/context None"
        );
        let pcm = loud_samples(SILENCE_WINDOW);
        custom_asr
            .runtime
            .push_reply(Ok(Transcription::Untimed("Vortac".to_owned())));
        custom_asr
            .runtime
            .push_reply(Ok(Transcription::Untimed("Kokoro".to_owned())));
        assert_eq!(
            custom_asr
                .transcribe(TurnId::new(11), &pcm, SPEECH_SAMPLE_RATE_HZ)
                .expect("first custom utterance succeeds"),
            "Vortac",
            "first custom utterance transcript preserved"
        );
        assert_eq!(
            custom_asr
                .transcribe(TurnId::new(12), &pcm, SPEECH_SAMPLE_RATE_HZ)
                .expect("second custom utterance succeeds"),
            "Kokoro",
            "second custom utterance transcript preserved"
        );
        let calls = custom_asr.runtime.recorded_calls.borrow();
        assert_eq!(
            calls.len(),
            2,
            "transcribe_loaded called for each non-silent utterance"
        );
        assert!(
            calls.iter().all(|(_, hint)| hint == &expected_custom),
            "every non-silent utterance receives custom TranscribeHint"
        );
    }

    #[test]
    fn with_vocabulary_caps_over_budget_terms_to_parakeet_limit() {
        let max_terms = SpeechModel::ParakeetTdt06bV3
            .spec()
            .vocab_max_terms()
            .expect("Parakeet model exposes vocab_max_terms budget");
        let over_budget: Vec<String> = (0..max_terms.saturating_add(50))
            .map(|idx| format!("Term{idx:03}"))
            .collect();
        let mut capped_asr =
            SpeechTranscriber::new(FakeScriberTranscriber::loaded()).with_vocabulary(&over_budget);
        assert_eq!(
            capped_asr.transcribe_hint().terms.len(),
            max_terms,
            "over-budget vocabulary is capped at Parakeet vocab_max_terms"
        );
        assert_eq!(
            capped_asr
                .transcribe_hint()
                .terms
                .first()
                .map(String::as_str),
            Some("Term000"),
            "capped terms preserve priority order from start"
        );
        assert_eq!(
            capped_asr.transcribe_hint().prompt,
            None,
            "Parakeet hint keeps prompt None"
        );
        assert_eq!(
            capped_asr.transcribe_hint().context,
            None,
            "Parakeet hint keeps context None"
        );
        capped_asr
            .runtime
            .push_reply(Ok(Transcription::Untimed("Term000".to_owned())));
        let pcm = loud_samples(SILENCE_WINDOW);
        let capped_text = capped_asr
            .transcribe(TurnId::new(13), &pcm, SPEECH_SAMPLE_RATE_HZ)
            .expect("over-budget transcribe succeeds");
        assert_eq!(capped_text, "Term000", "capped transcript preserved");
        assert_eq!(
            capped_asr
                .runtime
                .recorded_calls
                .borrow()
                .first()
                .map(|(_, hint)| hint.terms.len()),
            Some(max_terms),
            "runtime receives capped TranscribeHint"
        );
    }

    fn set_fake_language(fake: &mut FakeScriberTranscriber, language: Option<Language>) {
        fake.language = language;
        fake.switches.push(language);
    }

    /// A transcriber for `first` and `second` whose runtime answers with `replies` in order.
    fn pair_transcriber(
        first: Language,
        second: Language,
        replies: &[Result<&str, &str>],
    ) -> SpeechTranscriber<FakeScriberTranscriber> {
        let fake = FakeScriberTranscriber::loaded();
        for reply in replies {
            fake.push_reply(
                reply
                    .map(|text| Transcription::Untimed(text.to_owned()))
                    .map_err(|message| ScriberPortError(message.to_owned())),
            );
        }
        let mut asr = SpeechTranscriber::new(fake);
        asr.pair = Some(LanguagePair {
            first,
            second,
            set_language: set_fake_language,
        });
        asr
    }

    fn turn(asr: &mut SpeechTranscriber<FakeScriberTranscriber>) -> Result<String, PortError> {
        asr.transcribe(
            TurnId::new(30),
            &loud_samples(SILENCE_WINDOW),
            SPEECH_SAMPLE_RATE_HZ,
        )
    }

    #[test]
    fn text_in_either_language_takes_one_detected_transcription() {
        for (first, second, text) in [
            (Language::English, Language::Japanese, "駅はどこですか。"),
            (Language::Russian, Language::Korean, "Где вокзал?"),
            (Language::Russian, Language::Korean, "역이 어디예요?"),
        ] {
            let mut asr = pair_transcriber(first, second, &[Ok(text)]);
            assert_eq!(turn(&mut asr), Ok(text.to_owned()));
            assert_eq!(asr.runtime.recorded_languages.borrow().as_slice(), [None]);
            assert_eq!(asr.runtime.switches, [], "{text}");
        }
    }

    #[test]
    fn an_empty_or_foreign_result_is_transcribed_once_more_as_the_second_language() {
        for first_reply in ["", "สวัสดี", "Hello สวัสดี"] {
            let mut asr = pair_transcriber(
                Language::English,
                Language::Japanese,
                &[Ok(first_reply), Ok("こんにちは")],
            )
            .with_vocabulary(&["Vortac".to_owned()]);
            assert_eq!(turn(&mut asr), Ok("こんにちは".to_owned()), "{first_reply}");

            let samples = asr.runtime.recorded_samples.borrow();
            assert_eq!(samples.len(), 2, "exactly one more transcription");
            assert_eq!(samples[0], samples[1]);
            let calls = asr.runtime.recorded_calls.borrow();
            assert_eq!(calls[0].1, calls[1].1);
            assert_eq!(calls[1].1.terms, ["Vortac"]);
            assert_eq!(
                asr.runtime.recorded_languages.borrow().as_slice(),
                [None, Some(Language::Japanese)]
            );
        }
    }

    #[test]
    fn the_second_try_is_returned_as_it_is() {
        for second_reply in ["", "สวัสดี"] {
            let mut asr = pair_transcriber(
                Language::English,
                Language::Japanese,
                &[Ok(""), Ok(second_reply)],
            );
            assert_eq!(turn(&mut asr), Ok(second_reply.to_owned()));
            assert_eq!(asr.runtime.recorded_calls.borrow().len(), 2);
        }
    }

    #[test]
    fn the_turn_after_a_second_try_detects_again() {
        for second_reply in [Ok("こんにちは"), Err("metal decode failure")] {
            let mut asr = pair_transcriber(
                Language::English,
                Language::Japanese,
                &[Ok(""), second_reply, Ok("はい。")],
            );
            assert_eq!(
                turn(&mut asr),
                second_reply
                    .map(str::to_owned)
                    .map_err(|message| PortError::Failed(message.to_owned()))
            );
            assert_eq!(turn(&mut asr), Ok("はい。".to_owned()));
            assert_eq!(
                asr.runtime.recorded_languages.borrow().as_slice(),
                [None, Some(Language::Japanese), None]
            );
        }
    }

    #[test]
    fn one_input_language_never_tries_again_or_switches() {
        for reply in ["", "สวัสดี"] {
            let fake = FakeScriberTranscriber::loaded();
            fake.push_reply(Ok(Transcription::Untimed(reply.to_owned())));
            let mut asr = SpeechTranscriber::new(fake);
            assert_eq!(turn(&mut asr), Ok(reply.to_owned()));
            assert_eq!(asr.runtime.recorded_calls.borrow().len(), 1);
            assert_eq!(asr.runtime.switches, []);
        }
    }

    const HEARD: &str = "I have not eaten breakfast yet. I said not on top of tonight.";

    /// What an English and Japanese turn returns when `detected` is followed by `retried`.
    fn retried_turn(detected: &str, retried: &str) -> String {
        let mut asr = pair_transcriber(
            Language::English,
            Language::Japanese,
            &[Ok(detected), Ok(retried)],
        );
        let text = turn(&mut asr).expect("the turn succeeds");
        assert_eq!(asr.runtime.recorded_calls.borrow().len(), 2);
        text
    }

    #[test]
    fn japanese_turned_into_english_is_kept_as_japanese() {
        let kept = "I have not eaten breakfast yet. I said まだ食べていない。";
        assert_eq!(retried_turn(HEARD, kept), kept);
    }

    #[test]
    fn the_new_second_try_is_fixed_to_japanese_with_the_same_samples_and_hint() {
        for (first, second) in [
            (Language::English, Language::Japanese),
            (Language::Japanese, Language::English),
        ] {
            let mut asr = pair_transcriber(first, second, &[Ok(HEARD), Ok(HEARD)])
                .with_vocabulary(&["Vortac".to_owned()]);
            assert_eq!(turn(&mut asr), Ok(HEARD.to_owned()));

            assert_eq!(
                asr.runtime.recorded_languages.borrow().as_slice(),
                [None, Some(Language::Japanese)]
            );
            let samples = asr.runtime.recorded_samples.borrow();
            assert_eq!(samples[0], samples[1]);
            let calls = asr.runtime.recorded_calls.borrow();
            assert_eq!(calls[0].1, calls[1].1);
            assert_eq!(calls[1].1.terms, ["Vortac"]);
        }
    }

    #[test]
    fn a_second_reply_that_does_not_go_on_from_the_english_is_rejected() {
        for (detected, retried) in [
            (HEARD, HEARD),
            (HEARD, ""),
            (HEARD, "まだ食べていない。"),
            (
                "Really, just about forty-five minutes, short ride today.",
                "本当に、ちょっと45分の短い ride です。",
            ),
        ] {
            assert_eq!(retried_turn(detected, retried), detected, "{retried}");
        }
    }

    #[test]
    fn at_least_two_words_must_be_shared() {
        for (detected, retried, kept) in [
            ("I said no.", "I はい。", false),
            ("I said no.", "I said はい。", true),
            ("I'm not sure.", "I'm はい。", false),
            ("I’m not sure.", "I'm not はい。", true),
        ] {
            let expected = if kept { retried } else { detected };
            assert_eq!(retried_turn(detected, retried), expected, "{retried}");
        }
    }

    #[test]
    fn at_least_two_japanese_letters_must_follow_the_shared_words() {
        assert_eq!(retried_turn("I said no.", "I said え。"), "I said no.");
        assert_eq!(retried_turn("I said no.", "I said ええ。"), "I said ええ。");
    }

    #[test]
    fn shared_words_are_matched_without_case_or_punctuation() {
        let retried = "so how was your 2026? 電車で行きます。";
        assert_eq!(
            retried_turn("So, how was your 2026? I go to work by train.", retried),
            retried
        );
    }

    #[test]
    fn the_runtime_detects_again_after_the_new_second_try() {
        for (second_reply, expected) in [
            (Ok("I have まだ食べていない。"), "I have まだ食べていない。"),
            (Ok("Something else."), HEARD),
            (Err("metal decode failure"), HEARD),
        ] {
            let mut asr = pair_transcriber(
                Language::English,
                Language::Japanese,
                &[Ok(HEARD), second_reply, Ok("はい。")],
            );
            assert_eq!(turn(&mut asr), Ok(expected.to_owned()));
            assert_eq!(asr.runtime.switches.last(), Some(&None));
            assert_eq!(turn(&mut asr), Ok("はい。".to_owned()));
            assert_eq!(
                asr.runtime.recorded_languages.borrow().as_slice(),
                [None, Some(Language::Japanese), None]
            );
        }
    }

    #[test]
    fn a_result_that_holds_japanese_letters_is_not_tried_again() {
        for text in ["駅はどこですか。", "I said まだ食べていない。"] {
            let mut asr = pair_transcriber(Language::English, Language::Japanese, &[Ok(text)]);
            assert_eq!(turn(&mut asr), Ok(text.to_owned()));
            assert_eq!(asr.runtime.recorded_calls.borrow().len(), 1);
            assert_eq!(asr.runtime.switches, []);
        }
    }

    #[test]
    fn two_languages_alike_in_script_are_not_tried_again() {
        for (first, second, text) in [
            (
                Language::English,
                Language::Spanish,
                "Where is the station?",
            ),
            (Language::Russian, Language::Korean, "Where is the station?"),
        ] {
            let mut asr = pair_transcriber(first, second, &[Ok(text)]);
            assert_eq!(turn(&mut asr), Ok(text.to_owned()));
            assert_eq!(asr.runtime.recorded_calls.borrow().len(), 1);
            assert_eq!(asr.runtime.switches, []);
        }
    }

    #[test]
    fn switching_the_native_runtimes_language_keeps_its_model_and_path() {
        let path = "/nonexistent/qwen3-asr.gguf";
        let mut asr =
            SpeechTranscriber::open(path, Language::English, Some(Language::Spanish), None);
        let set_language = asr.pair.as_ref().expect("a pair").set_language;
        set_language(&mut asr.runtime, Some(Language::Spanish));
        set_language(&mut asr.runtime, None);
        assert_eq!(asr.active_model(), SpeechModel::Qwen3Asr17b);
        assert_eq!(asr.missing_model().as_deref(), Some(path));
    }
}
