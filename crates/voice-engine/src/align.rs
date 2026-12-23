//! Incremental alignment of synthesized PCM against display text.

use std::ops::Range;
use std::time::Duration;

use voice_core::Language;

#[derive(Clone, Copy)]
pub(crate) struct PieceTime {
    pub start: Duration,
    pub end: Duration,
}

pub(crate) trait WordAligner {
    fn align(&mut self, pcm: &[f32], rate: u32, pieces: &[&str]) -> Option<Vec<PieceTime>>;
}

#[derive(Debug)]
pub(crate) struct NewlyTimedWord {
    pub range: Range<usize>,
    pub start: Duration,
}

struct PhraseWordPlan<'a> {
    pieces: Vec<&'a str>,
    words: Vec<(Range<usize>, usize)>,
}

impl<'a> PhraseWordPlan<'a> {
    fn new(text: &'a str, language: Language) -> Self {
        let mut plan = Self {
            pieces: Vec::new(),
            words: Vec::new(),
        };
        #[cfg(feature = "japanese")]
        if language == Language::Japanese
            && let Ok(words) = crate::split_japanese(text)
        {
            let mut offset = 0_usize;
            for word in words {
                let start = offset;
                let first = plan.pieces.len();
                for surface in word.pieces {
                    let end = offset.saturating_add(surface.len());
                    if let Some(piece) = text.get(offset..end).filter(|slice| alignable(slice)) {
                        plan.pieces.push(piece);
                    }
                    offset = end;
                }
                if first < plan.pieces.len() {
                    plan.words.push((start..offset, first));
                }
            }
            return plan;
        }
        #[cfg(not(feature = "japanese"))]
        let _: Language = language;
        for word in text.split_whitespace().filter(|word| alignable(word)) {
            let start = word.as_ptr().addr().saturating_sub(text.as_ptr().addr());
            plan.words
                .push((start..start.saturating_add(word.len()), plan.pieces.len()));
            plan.pieces.push(word);
        }
        plan
    }
}

fn alignable(piece: &str) -> bool {
    piece.chars().any(char::is_alphanumeric)
}

pub(crate) struct IncrementalAligner<'a> {
    plan: PhraseWordPlan<'a>,
    pcm: Vec<f32>,
    last_pass: Option<Vec<PieceTime>>,
    settled: Vec<bool>,
    audio_end: Duration,
}

impl<'a> IncrementalAligner<'a> {
    pub(crate) fn new(text: &'a str, language: Language) -> Self {
        let plan = PhraseWordPlan::new(text, language);
        Self {
            settled: vec![false; plan.words.len()],
            plan,
            pcm: Vec::new(),
            last_pass: None,
            audio_end: Duration::ZERO,
        }
    }

    pub(crate) fn push(
        &mut self,
        aligner: &mut dyn WordAligner,
        pcm: &[f32],
        rate: u32,
    ) -> Vec<NewlyTimedWord> {
        if self.settled.iter().all(|settled| *settled) {
            return Vec::new();
        }
        self.pcm.extend_from_slice(pcm);
        let nanos = u64::try_from(self.pcm.len())
            .unwrap_or(u64::MAX)
            .saturating_mul(1_000_000_000)
            .checked_div(u64::from(rate));
        let Some(nanos) = nanos else {
            return Vec::new();
        };
        self.audio_end = Duration::from_nanos(nanos);
        self.last_pass = aligner.align(&self.pcm, rate, &self.plan.pieces);
        self.settle(self.audio_end.checked_sub(Duration::from_millis(250)))
    }

    pub(crate) fn finish(&mut self) -> Vec<NewlyTimedWord> {
        self.settle(Some(Duration::MAX))
    }

    fn settle(&mut self, cutoff: Option<Duration>) -> Vec<NewlyTimedWord> {
        let (Some(times), Some(cutoff)) = (&self.last_pass, cutoff) else {
            return Vec::new();
        };
        self.plan
            .words
            .iter()
            .zip(&mut self.settled)
            .filter_map(|((range, first), settled)| {
                let time = times.get(*first)?;
                if *settled || time.end > cutoff {
                    return None;
                }
                *settled = true;
                Some(NewlyTimedWord {
                    range: range.clone(),
                    start: time.start,
                })
            })
            .collect()
    }
}

#[cfg(all(feature = "conversation", target_os = "macos"))]
pub(crate) struct NativeWordAligner(qwen3_tts_mlx::Aligner);

#[cfg(all(feature = "conversation", target_os = "macos"))]
impl NativeWordAligner {
    pub(crate) fn load(path: &std::path::Path) -> Result<Self, voice_core::ports::PortError> {
        qwen3_tts_mlx::Aligner::load(path).map(Self).map_err(|err| {
            voice_core::ports::PortError::Failed(format!(
                "cannot load word aligner from {}: {err}",
                path.display()
            ))
        })
    }
}

#[cfg(all(feature = "conversation", target_os = "macos"))]
impl WordAligner for NativeWordAligner {
    fn align(&mut self, pcm: &[f32], rate: u32, pieces: &[&str]) -> Option<Vec<PieceTime>> {
        self.0.align(pcm, rate, pieces).ok().map(|times| {
            times
                .into_iter()
                .map(|time| PieceTime {
                    start: time.start,
                    end: time.end,
                })
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(feature = "conversation", target_os = "macos"))]
    #[test]
    fn native_aligner_names_missing_and_incomplete_model_paths() {
        let parent = tempfile::tempdir().expect("temporary model directory");
        for path in [parent.path().join("missing"), parent.path().to_owned()] {
            assert!(matches!(
                NativeWordAligner::load(&path),
                Err(voice_core::ports::PortError::Failed(message))
                    if message.contains(&path.display().to_string())
            ));
        }
    }

    #[cfg(all(feature = "conversation", feature = "japanese", target_os = "macos"))]
    #[test]
    #[ignore = "requires local TTS and aligner checkpoints"]
    fn aligns_real_synthesized_japanese_audio() {
        use voice_core::TurnId;
        use voice_core::ports::{AudioChunk, TtsEngine};

        let model = std::env::var("VOICE_SMOKE_TTS_MODEL").expect("set a local TTS model folder");
        let aligner_dir = std::env::var_os("VOICE_SMOKE_ALIGNER_MODEL")
            .expect("set a local aligner model folder");
        let config = crate::tts::MlxTtsConfig::for_model(&model, None);
        let mut aligner =
            NativeWordAligner::load(std::path::Path::new(&aligner_dir)).expect("load aligner");
        let language = Language::Japanese;
        let mut tts =
            crate::tts::NativeQwen3Tts::load(config, language, Vec::new()).expect("load TTS");
        let text = "今日は晴れです。";
        let mut timing = IncrementalAligner::new(text, language);
        let mut words = Vec::new();
        let turn = TurnId::new(1);
        tts.synthesize_clause(
            turn,
            text,
            &crate::ActiveTurnCancel::with_active(turn),
            &mut |chunk: AudioChunk| {
                words.extend(timing.push(&mut aligner, &chunk.pcm, chunk.sample_rate_hz));
            },
        )
        .expect("synthesize Japanese speech");
        words.extend(timing.finish());
        assert_eq!(words.len(), timing.plan.words.len());
        assert!(words.len() > 1, "expected several timed display words");
        assert!(words.windows(2).all(|pair| match pair {
            [first, second] => first.start <= second.start,
            _ => false,
        }));
    }

    #[test]
    fn plans_whitespace_words_and_skips_punctuation() {
        let text = " Hi!  — ' café ";
        let plan = PhraseWordPlan::new(text, Language::English);
        assert_eq!(plan.pieces, ["Hi!", "café"]);
        assert_eq!(plan.words, [(1..4, 0), (12..17, 1)]);
    }

    #[cfg(feature = "japanese")]
    #[test]
    fn maps_japanese_pieces_to_display_words() {
        let text = "「三時間。」";
        let plan = PhraseWordPlan::new(text, Language::Japanese);
        assert_eq!(plan.pieces, ["三", "時間"]);
        assert_eq!(plan.words, [(3..12, 0)]);
    }

    struct FakeAligner(usize);

    impl WordAligner for FakeAligner {
        fn align(&mut self, _: &[f32], _: u32, pieces: &[&str]) -> Option<Vec<PieceTime>> {
            self.0 = self.0.saturating_add(1);
            assert_eq!(pieces, ["first", "second"]);
            Some(vec![
                PieceTime {
                    start: Duration::from_millis(10),
                    end: Duration::from_millis(100),
                },
                PieceTime {
                    start: Duration::from_millis(110),
                    end: Duration::from_millis(200),
                },
            ])
        }
    }

    #[test]
    fn settles_at_250_ms_and_finalizes_without_another_pass() {
        let mut aligner = FakeAligner(0);
        let mut phrase = IncrementalAligner::new("first second", Language::English);
        assert!(phrase.push(&mut aligner, &[0.0; 349], 1_000).is_empty());
        let first = phrase.push(&mut aligner, &[0.0], 1_000);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].range, 0..5);
        assert_eq!(first[0].start, Duration::from_millis(10));
        let last = phrase.finish();
        assert_eq!(last.len(), 1);
        assert_eq!(last[0].range, 6..12);
        assert!(phrase.finish().is_empty());
        assert_eq!(aligner.0, 2);
    }
}
