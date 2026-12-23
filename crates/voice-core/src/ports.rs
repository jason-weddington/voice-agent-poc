//! Synchronous port traits and error contracts implemented by runtime adapters outside `voice-core`.

use core::fmt;

use crate::{ChatMessage, ResponderEvent, SessionState, TurnId};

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

/// Error returned by synchronous runtime port implementations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortError {
    /// Operation stopped because the turn was cancelled (for example, via barge-in).
    Cancelled,
    /// Underlying device, model, or worker is not currently available.
    Unavailable(String),
    /// Operation failed with an adapter-specific diagnostic message.
    Failed(String),
    /// The provider rejected the configured credentials.
    AuthRefused(String),
    /// The provider did not recognize the configured model.
    UnknownModel(String),
}

impl fmt::Display for PortError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("port operation cancelled"),
            Self::Unavailable(msg) => write!(f, "port unavailable: {msg}"),
            Self::AuthRefused(msg) => write!(f, "port authentication refused: {msg}"),
            Self::UnknownModel(msg) => write!(f, "port model unknown: {msg}"),
            Self::Failed(msg) => write!(f, "port operation failed: {msg}"),
        }
    }
}

impl core::error::Error for PortError {}

/// Cooperative cancellation probe checked by streaming LLM and TTS adapters.
pub trait CancelCheck {
    /// Returns `true` when `turn_id` has been superseded or cancelled.
    fn is_cancelled(&self, turn_id: TurnId) -> bool;
}

/// Static audio format metadata reported by a [`VadPort`] implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VadInfo {
    /// Expected mono input sample rate in hertz (16 kHz for Silero VAD).
    pub sample_rate: u32,
    /// Number of mono samples consumed per VAD frame (512 samples = 32 ms at 16 kHz).
    pub frame_samples: usize,
}

/// Batch of VAD speech probabilities produced by [`VadPort::feed`].
#[derive(Debug, Clone, PartialEq)]
pub struct VadFrames {
    /// Speech probabilities in `[0.0, 1.0]` for each completed frame.
    pub probs: Vec<f32>,
    /// Zero-based index of the first frame in `probs`.
    pub first_frame: u64,
}

/// Mono PCM audio chunk exchanged across [`DuplexAudio`] and [`TtsEngine`] ports.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioChunk {
    /// Mono 32-bit floating-point PCM samples.
    pub pcm: Vec<f32>,
    /// Sample rate of `pcm` in hertz.
    pub sample_rate_hz: u32,
}

/// Full-duplex audio capture and playback port.
pub trait DuplexAudio {
    /// Returns the capture stream sample rate in hertz.
    fn capture_sample_rate_hz(&self) -> u32;

    /// Returns the playback stream sample rate in hertz.
    fn playback_sample_rate_hz(&self) -> u32;

    /// Pops the next available echo-cancelled capture chunk, or `None` if no chunk is ready.
    ///
    /// # Errors
    ///
    /// Returns [`PortError`] if the capture stream failed or is unavailable.
    fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError>;

    /// Queues a synthesized playback audio chunk associated with `turn_id`.
    ///
    /// # Errors
    ///
    /// Returns [`PortError`] if the playback stream failed or the turn was cancelled.
    fn write_playback(&mut self, turn_id: TurnId, chunk: &AudioChunk) -> Result<(), PortError>;

    /// Immediately fades and flushes any queued playback audio for `turn_id`.
    ///
    /// # Errors
    ///
    /// Returns [`PortError`] if the playback stream cannot be flushed.
    fn flush_playback(&mut self, turn_id: TurnId) -> Result<(), PortError>;
}

/// Streaming voice activity detector port matching `scriber_engine::VadRuntime`.
pub trait VadPort {
    /// Returns the detector's required sample rate and frame size.
    fn info(&self) -> VadInfo;

    /// Feeds mono PCM samples and returns probabilities for any completed frames.
    ///
    /// # Errors
    ///
    /// Returns [`PortError`] if inference fails or the detector is unavailable.
    fn feed(&mut self, samples: &[f32]) -> Result<VadFrames, PortError>;

    /// Flushes any trailing buffered samples inside the detector.
    fn flush(&mut self);

    /// Resets internal recurrent VAD state between sessions or utterances.
    fn reset(&mut self);
}

/// Synchronous speech-to-text transcription port.
pub trait TranscriberPort {
    /// Transcribes a committed utterance for `turn_id` and returns the filtered text.
    ///
    /// # Errors
    ///
    /// Returns [`PortError`] if transcription fails or is cancelled.
    fn transcribe(
        &mut self,
        turn_id: TurnId,
        pcm: &[f32],
        sample_rate_hz: u32,
    ) -> Result<String, PortError>;
}

/// Streaming responder / LLM client port.
pub trait LlmClient {
    /// Streams [`ResponderEvent`] items for `messages` via `on_event` until completion or cancellation.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Cancelled`] when `cancel.is_cancelled(turn_id)` becomes `true`, or another
    /// [`PortError`] on transport or model failure.
    fn stream_response(
        &mut self,
        turn_id: TurnId,
        messages: &[ChatMessage],
        cancel: &dyn CancelCheck,
        on_event: &mut dyn FnMut(ResponderEvent),
    ) -> Result<(), PortError>;
}

/// Streaming text-to-speech synthesis port.
pub trait TtsEngine {
    /// Synthesizes `clause_text` for `turn_id`, delivering mono PCM [`AudioChunk`] slices via `on_chunk`.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Cancelled`] when `cancel.is_cancelled(turn_id)` becomes `true`, or another
    /// [`PortError`] if synthesis fails.
    fn synthesize_clause(
        &mut self,
        turn_id: TurnId,
        clause_text: &str,
        cancel: &dyn CancelCheck,
        on_chunk: &mut dyn FnMut(AudioChunk),
    ) -> Result<(), PortError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        FakeCancelCheck, FakeClock, FakeDuplexAudio, FakeLlmClient, FakeTranscriberPort,
        FakeTtsEngine, FakeVadPort, RecordingSink,
    };

    #[test]
    fn port_error_formats_all_variants() {
        assert_eq!(
            PortError::Cancelled.to_string(),
            "port operation cancelled",
            "Cancelled Display"
        );
        assert_eq!(
            PortError::Unavailable("mic".to_owned()).to_string(),
            "port unavailable: mic",
            "Unavailable Display"
        );
        assert_eq!(
            PortError::AuthRefused("key".to_owned()).to_string(),
            "port authentication refused: key"
        );
        assert_eq!(
            PortError::UnknownModel("model".to_owned()).to_string(),
            "port model unknown: model"
        );
        assert_eq!(
            PortError::Failed("timeout".to_owned()).to_string(),
            "port operation failed: timeout",
            "Failed Display"
        );
    }

    #[test]
    fn clock_sink_audio_and_vad_work_as_trait_objects() {
        let clock = FakeClock::scripted([42]);
        let clock_obj: &dyn Clock = &clock;
        assert_eq!(clock_obj.now_ms(), 42, "dyn Clock returns scripted time");
        clock.assert_exhausted();

        let mut sink = RecordingSink::default();
        let sink_obj: &mut dyn EventSink = &mut sink;
        sink_obj.on_transition(SessionState::Idle, SessionState::UserSpeaking, 42);
        assert_eq!(
            sink.records,
            vec![(SessionState::Idle, SessionState::UserSpeaking, 42)],
            "dyn EventSink records transition"
        );

        let turn_id = TurnId::new(1);
        let mut audio = FakeDuplexAudio::new(16_000, 24_000);
        audio.push_capture(AudioChunk {
            pcm: vec![0.1, -0.1],
            sample_rate_hz: 16_000,
        });
        let audio_obj: &mut dyn DuplexAudio = &mut audio;
        assert_eq!(audio_obj.capture_sample_rate_hz(), 16_000, "capture rate");
        assert_eq!(audio_obj.playback_sample_rate_hz(), 24_000, "playback rate");
        let captured = audio_obj
            .read_capture()
            .expect("capture read succeeds")
            .expect("chunk is present");
        assert_eq!(captured.sample_rate_hz, 16_000, "chunk rate matches");
        assert_eq!(
            audio_obj.read_capture().expect("empty capture succeeds"),
            None,
            "second capture read is empty"
        );
        audio_obj
            .write_playback(
                turn_id,
                &AudioChunk {
                    pcm: vec![0.25],
                    sample_rate_hz: 24_000,
                },
            )
            .expect("playback write succeeds");
        audio_obj
            .flush_playback(turn_id)
            .expect("flush playback succeeds");
        assert!(audio.played().is_empty(), "flush clears queued playback");
        assert_eq!(
            audio.flushed_turns(),
            &[turn_id],
            "flush records flushed turn"
        );

        let mut vad = FakeVadPort::new(16_000, 512);
        vad.enqueue_probs([0.85]);
        let vad_obj: &mut dyn VadPort = &mut vad;
        assert_eq!(
            vad_obj.info(),
            VadInfo {
                sample_rate: 16_000,
                frame_samples: 512,
            },
            "dyn VadPort info"
        );
        let frames = vad_obj.feed(&[0.0; 512]).expect("vad feed succeeds");
        assert_eq!(frames.first_frame, 0, "first frame index starts at 0");
        assert_eq!(frames.probs.len(), 1, "one probability returned");
        vad_obj.flush();
        vad_obj.reset();
        assert!(vad.was_flushed(), "flush flag set");
        assert!(vad.was_reset(), "reset flag set");
    }

    #[test]
    fn cancel_transcriber_llm_and_tts_work_as_trait_objects() {
        let turn_id = TurnId::new(1);
        let cancel_live = FakeCancelCheck::active();
        let cancel_obj: &dyn CancelCheck = &cancel_live;
        assert!(
            !cancel_obj.is_cancelled(turn_id),
            "active turn not cancelled"
        );

        let mut stt = FakeTranscriberPort::with_transcript("hello there");
        let stt_obj: &mut dyn TranscriberPort = &mut stt;
        let transcript = stt_obj
            .transcribe(turn_id, &[0.0; 512], 16_000)
            .expect("transcribe succeeds");
        assert_eq!(
            transcript, "hello there",
            "dyn TranscriberPort returns text"
        );

        let mut llm = FakeLlmClient::new(vec![
            ResponderEvent::TextDelta("Hi!".to_owned()),
            ResponderEvent::TurnComplete,
        ]);
        let llm_obj: &mut dyn LlmClient = &mut llm;
        let mut llm_events = Vec::new();
        let mut on_llm_event = |ev| llm_events.push(ev);
        llm_obj
            .stream_response(
                turn_id,
                &[ChatMessage::user(transcript)],
                cancel_obj,
                &mut on_llm_event,
            )
            .expect("llm stream succeeds");
        let cancelled = FakeCancelCheck::only(turn_id);
        assert_eq!(
            llm_obj.stream_response(turn_id, &[], &cancelled, &mut on_llm_event),
            Err(PortError::Cancelled),
            "cancelled llm returns PortError::Cancelled"
        );
        assert_eq!(
            llm_events.len(),
            2,
            "two responder events delivered before cancellation"
        );

        let mut tts = FakeTtsEngine::new(vec![AudioChunk {
            pcm: vec![0.5, 0.25],
            sample_rate_hz: 24_000,
        }]);
        let tts_obj: &mut dyn TtsEngine = &mut tts;
        let mut tts_chunks = Vec::new();
        let mut on_tts_chunk = |chunk| tts_chunks.push(chunk);
        tts_obj
            .synthesize_clause(turn_id, "Hi!", cancel_obj, &mut on_tts_chunk)
            .expect("tts synth succeeds");
        assert_eq!(
            tts_obj.synthesize_clause(turn_id, "Hi!", &cancelled, &mut on_tts_chunk),
            Err(PortError::Cancelled),
            "cancelled tts returns PortError::Cancelled"
        );
        assert_eq!(
            tts_chunks.len(),
            1,
            "one synthesized chunk delivered before cancellation"
        );
    }
}
