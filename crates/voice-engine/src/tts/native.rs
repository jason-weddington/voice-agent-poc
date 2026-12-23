//! Native `CustomVoice` inference on the session's speech thread.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use qwen3_tts_mlx::{
    PcmChunk, SynthesisRequest, Synthesizer,
    config::{GenerationConfig, ModelConfig},
};
use voice_core::{
    Language, TurnId,
    ports::{AudioChunk, CancelCheck, PortError, TtsEngine},
};

use super::{MlxTtsConfig, model};
use crate::phrase::PhraseSynthesizer;

/// A loaded Qwen3 synthesizer and its session's speech settings.
pub struct NativeQwen3Tts {
    synthesizer: Synthesizer,
    speaker: String,
    instruct: Option<String>,
    language: Language,
    alternatives: Vec<Language>,
    generation: GenerationConfig,
    samples_per_frame: usize,
}

fn select_speaker<'a>(config: &'a serde_json::Value, explicit: Option<&str>) -> Option<&'a str> {
    let speakers = config.get("talker_config")?.get("spk_id")?.as_object()?;
    explicit
        .into_iter()
        .chain(["ryan", "aiden", "serena"])
        .find_map(|preferred| {
            speakers
                .keys()
                .find(|name| name.eq_ignore_ascii_case(preferred))
        })
        .or_else(|| speakers.keys().next())
        .map(String::as_str)
}

impl NativeQwen3Tts {
    /// Loads the model. Each clause is spoken in `language`, unless it has a letter that
    /// `language` is not written with and one of `alternatives` is (see [`Language::for_text`]).
    pub(crate) fn load(
        config: MlxTtsConfig,
        language: Language,
        alternatives: Vec<Language>,
    ) -> Result<Self, PortError> {
        config.validate()?;
        let path = model::resolve(&config.model)?;
        let startup_error = |detail: &dyn std::fmt::Display| {
            PortError::Failed(format!(
                "initialize Qwen3 TTS at {}: {detail}",
                path.display()
            ))
        };
        let json = std::fs::read(path.join("config.json")).map_err(|err| startup_error(&err))?;
        let json = serde_json::from_slice(&json).map_err(|err| startup_error(&err))?;
        let speaker = select_speaker(&json, config.voice.as_deref())
            .ok_or_else(|| startup_error(&"checkpoint declares no CustomVoice speakers"))?;
        let checkpoint = ModelConfig::load(&path).map_err(|err| startup_error(&err))?;
        Ok(Self {
            generation: checkpoint.generation,
            samples_per_frame: checkpoint.speech_tokenizer.decode_upsample_rate,
            synthesizer: Synthesizer::load(&path).map_err(|err| startup_error(&err))?,
            speaker: speaker.to_owned(),
            instruct: config.instruct,
            language,
            alternatives,
        })
    }

    fn request<'a>(&'a self, text: &'a str) -> SynthesisRequest<'a> {
        request(
            text,
            &self.speaker,
            self.language,
            &self.alternatives,
            self.instruct.as_deref(),
        )
    }

    pub(crate) fn warm_up(&self) -> Result<(), PortError> {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut produced_audio = false;
        for chunk in self.synthesizer.stream(self.request("Ready."), cancel) {
            let chunk = chunk.map_err(|err| PortError::Failed(format!("warm Qwen3 TTS: {err}")))?;
            produced_audio |= !chunk.samples.is_empty();
        }
        if !produced_audio {
            return Err(PortError::Failed(
                "warm Qwen3 TTS: no audio produced".to_owned(),
            ));
        }
        Ok(())
    }
}

fn request<'a>(
    text: &'a str,
    speaker: &'a str,
    language: Language,
    alternatives: &[Language],
    instruct: Option<&'a str>,
) -> SynthesisRequest<'a> {
    SynthesisRequest {
        text,
        speaker,
        language: language.for_text(text, alternatives).english_name(),
        instruct,
        seed: None,
        generation: None,
    }
}

fn deliver<E: std::fmt::Display>(
    mut chunks: impl Iterator<Item = Result<PcmChunk, E>>,
    cancelled: impl Fn() -> bool,
    stop: &AtomicBool,
    on_chunk: &mut dyn FnMut(AudioChunk),
) -> Result<(), PortError> {
    loop {
        if cancelled() {
            stop.store(true, Ordering::Release);
            return Err(PortError::Cancelled);
        }
        let chunk = chunks.next();
        if cancelled() {
            stop.store(true, Ordering::Release);
            return Err(PortError::Cancelled);
        }
        let Some(chunk) = chunk else {
            return Ok(());
        };
        let chunk = chunk
            .map_err(|err| PortError::Failed(format!("synthesize Qwen3 TTS clause: {err}")))?;
        on_chunk(AudioChunk {
            pcm: chunk.samples,
            sample_rate_hz: 24_000,
        });
    }
}

impl PhraseSynthesizer for NativeQwen3Tts {
    fn max_new_tokens(&self) -> usize {
        self.generation.max_new_tokens
    }

    fn samples_per_frame(&self) -> usize {
        self.samples_per_frame
    }

    fn synthesize(
        &mut self,
        text: &str,
        language: Language,
        seed: u64,
        max_frames: usize,
        stop: &Arc<AtomicBool>,
    ) -> Result<Vec<f32>, PortError> {
        let request = SynthesisRequest {
            language: language.english_name(),
            seed: Some(seed),
            generation: Some(GenerationConfig {
                max_new_tokens: max_frames,
                ..self.generation
            }),
            ..self.request(text)
        };
        let mut pcm = Vec::new();
        deliver(
            self.synthesizer.stream(request, Arc::clone(stop)),
            || stop.load(Ordering::Acquire),
            stop,
            &mut |chunk| pcm.extend(chunk.pcm),
        )?;
        Ok(pcm)
    }
}

impl TtsEngine for NativeQwen3Tts {
    fn synthesize_clause(
        &mut self,
        turn_id: TurnId,
        clause_text: &str,
        cancel: &dyn CancelCheck,
        on_chunk: &mut dyn FnMut(AudioChunk),
    ) -> Result<(), PortError> {
        let stop = Arc::new(AtomicBool::new(false));
        let chunks = self
            .synthesizer
            .stream(self.request(clause_text), Arc::clone(&stop));
        deliver(chunks, || cancel.is_cancelled(turn_id), &stop, on_chunk)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::ActiveTurnCancel;

    #[test]
    fn missing_and_incomplete_checkpoints_fail_at_startup() {
        let dir = tempfile::tempdir().expect("checkpoint parent");
        for path in [dir.path().join("missing"), dir.path().to_owned()] {
            let config = MlxTtsConfig::for_model(path.to_str().expect("UTF-8 path"), None);
            assert!(
                matches!(NativeQwen3Tts::load(config, Language::English, Vec::new()),
                Err(PortError::Failed(message)) if message.contains("Qwen3 TTS checkpoint")
                    && message.contains(path.to_str().expect("UTF-8 path"))
                    && message.contains("config.json"))
            );
        }
    }

    #[test]
    fn requests_keep_checkpoint_defaults_and_select_speakers() {
        let config: serde_json::Value = serde_json::from_str(
            r#"{"talker_config":{"spk_id":{"zoe":1,"alice":2,"aiden":3,"ryan":4}}}"#,
        )
        .expect("config");
        let explicit = select_speaker(&config, Some("ALICE")).expect("explicit speaker");
        let styled = request("Hello.", explicit, Language::English, &[], Some("Quietly"));
        assert_eq!(styled.text, "Hello.");
        assert_eq!(styled.speaker, "alice");
        assert_eq!(styled.language, "English");
        assert_eq!(styled.instruct, Some("Quietly"));
        assert!(styled.seed.is_none() && styled.generation.is_none());
        let fallback = select_speaker(&config, Some("missing")).expect("fallback");
        let plain = request("Hello.", fallback, Language::English, &[], None);
        let japanese = request("こんにちは。", fallback, Language::Japanese, &[], None);
        assert_eq!(japanese.language, "Japanese");
        assert_eq!(plain.speaker, "ryan");
        assert_eq!(plain.instruct, None);
        let custom: serde_json::Value =
            serde_json::from_str(r#"{"talker_config":{"spk_id":{"zoe":1,"alice":2}}}"#)
                .expect("custom config");
        assert_eq!(select_speaker(&custom, None), Some("zoe"));
    }

    #[test]
    fn each_clause_is_requested_in_the_alternative_it_is_written_in() {
        let alternatives = [Language::English, Language::Japanese];
        for (text, expected) in [
            ("駅はどこですか。", "Japanese"),
            ("Now you try.", "English"),
        ] {
            let request = request(text, "ryan", Language::English, &alternatives, None);
            assert_eq!(request.language, expected, "{text}");
        }
    }

    #[test]
    fn mixed_reply_requests_synthesis_in_both_languages() {
        let alternatives = [Language::English, Language::Japanese];
        let mut splitter =
            voice_core::ClauseSplitter::new(voice_core::ClauseSplitterConfig::default())
                .expect("default clause config");
        let clauses = splitter.push("Can you tell me where the station is? 駅はどこですか。");
        let tail = splitter.finish();
        let languages: Vec<_> = clauses
            .iter()
            .chain(tail.iter())
            .map(|clause| {
                request(&clause.text, "ryan", Language::English, &alternatives, None).language
            })
            .collect();
        assert_eq!(languages, ["English", "Japanese"]);
    }

    #[test]
    fn without_alternatives_every_clause_is_requested_in_the_reply_language() {
        let request = request("駅はどこですか。", "ryan", Language::English, &[], None);
        assert_eq!(request.language, "English");
    }

    #[test]
    fn callback_receives_pcm_before_next_poll_and_can_cancel() {
        let delivered = Cell::new(false);
        let mut first = true;
        let chunks = std::iter::from_fn(|| {
            assert!(first, "stream polled after cancellation");
            first = false;
            Some(Ok::<_, &str>(PcmChunk {
                samples: vec![0.25],
            }))
        });
        let stop = AtomicBool::new(false);
        let result = deliver(chunks, || delivered.get(), &stop, &mut |chunk| {
            assert_eq!(chunk.sample_rate_hz, 24_000);
            assert_eq!(chunk.pcm, [0.25]);
            delivered.set(true);
        });
        assert!(matches!(result, Err(PortError::Cancelled)));
        assert!(delivered.get() && stop.load(Ordering::Acquire));
    }

    #[test]
    fn stream_failure_after_pcm_reaches_caller() {
        let delivered = Cell::new(false);
        let mut chunks = [
            Ok(PcmChunk {
                samples: vec![0.25],
            }),
            Err("decoder failed"),
        ]
        .into_iter();
        let mut second = false;
        let stream = std::iter::from_fn(|| {
            if second {
                assert!(delivered.get());
            }
            second = true;
            chunks.next()
        });
        let result = deliver(stream, || false, &AtomicBool::new(false), &mut |_| {
            delivered.set(true);
        });
        assert!(matches!(result, Err(PortError::Failed(message))
            if message == "synthesize Qwen3 TTS clause: decoder failed"));
    }

    #[test]
    #[ignore = "requires the stock Qwen3 1.7B 8-bit checkpoint and Metal"]
    fn stock_checkpoint_streams_pcm_and_cancels() {
        let path = std::env::var("QWEN3_TTS_MODEL_DIR").expect("stock checkpoint directory");
        let mut tts = NativeQwen3Tts::load(
            MlxTtsConfig::for_model(&path, Some("ryan")),
            Language::English,
            Vec::new(),
        )
        .expect("load stock checkpoint");
        tts.warm_up().expect("warm stock checkpoint");
        let turn = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn);
        let mut sampled = 0usize;
        let text = "Testing local speech synthesis with several words in the sentence.";
        tts.synthesize_clause(turn, text, &cancel, &mut |chunk| {
            assert_eq!(chunk.sample_rate_hz, 24_000);
            assert!(chunk.pcm.iter().all(|sample| sample.is_finite()));
            assert_ne!(chunk.pcm, [0.0_f32; 0]);
            sampled += chunk.pcm.len();
        })
        .expect("synthesize stock checkpoint");
        assert!(sampled > 7_680);
        let mut callbacks = 0;
        let result = tts.synthesize_clause(turn, text, &cancel, &mut |_| {
            callbacks += 1;
            assert!(cancel.cancel_turn(turn));
        });
        assert!(matches!(result, Err(PortError::Cancelled)));
        assert_eq!(callbacks, 1);
    }
}
