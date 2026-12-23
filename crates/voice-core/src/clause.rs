//! UTF-8-safe low-latency clause splitting for streaming TTS synthesis.

use std::collections::VecDeque;

use crate::config::{ClauseSplitterConfig, ConfigError};

/// Incremental clause splitter balancing first-clause TTFA against prosody.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClauseSplitter {
    config: ClauseSplitterConfig,
    buffer: VecDeque<char>,
    first_clause_emitted: bool,
}

impl ClauseSplitter {
    /// Creates a new [`ClauseSplitter`] after validating `config`.
    ///
    /// # Errors
    ///
    /// Propagates any [`ConfigError`] from [`ClauseSplitterConfig::validate`].
    pub fn new(config: ClauseSplitterConfig) -> Result<Self, ConfigError> {
        config.validate()?;
        Ok(Self::from_validated(config))
    }

    /// Creates a [`ClauseSplitter`] from an already-validated [`ClauseSplitterConfig`].
    #[must_use]
    pub(crate) const fn from_validated(config: ClauseSplitterConfig) -> Self {
        Self {
            config,
            buffer: VecDeque::new(),
            first_clause_emitted: false,
        }
    }

    /// Returns the active [`ClauseSplitterConfig`].
    #[must_use]
    pub const fn config(&self) -> ClauseSplitterConfig {
        self.config
    }

    /// Appends a streaming text delta and returns zero or more ready, trimmed clauses.
    pub fn push(&mut self, delta: &str) -> Vec<String> {
        self.buffer.extend(delta.chars());
        let mut clauses = Vec::new();
        loop {
            self.trim_leading_whitespace();
            let mut last_whitespace_idx: Option<usize> = None;
            let mut split_len: Option<usize> = None;

            for (idx, &ch) in self.buffer.iter().enumerate() {
                let count = idx.saturating_add(1);
                if is_sentence_punctuation(ch) {
                    split_len = Some(count);
                    break;
                }
                if is_clause_punctuation(ch)
                    && (self.first_clause_emitted || count >= self.config.min_first_clause_chars)
                {
                    split_len = Some(count);
                    break;
                }
                if ch.is_whitespace() {
                    last_whitespace_idx = Some(idx);
                }
                if count == self.config.max_clause_chars {
                    split_len = Some(last_whitespace_idx.map_or(count, |ws| ws.saturating_add(1)));
                    break;
                }
            }

            let Some(take) = split_len else {
                break;
            };
            let raw: String = self.buffer.drain(..take).collect();
            self.first_clause_emitted = true;
            clauses.push(raw.trim().to_owned());
        }
        clauses
    }

    /// Flushes any remaining trimmed non-empty text and resets first-clause mode for the next segment or turn.
    pub fn finish(&mut self) -> Option<String> {
        self.trim_leading_whitespace();
        self.first_clause_emitted = false;
        if self.buffer.is_empty() {
            return None;
        }
        let raw: String = self.buffer.drain(..).collect();
        Some(raw.trim().to_owned())
    }

    /// Discards all buffered text and resets first-clause mode.
    pub fn reset(&mut self) {
        self.buffer.clear();
        self.first_clause_emitted = false;
    }

    fn trim_leading_whitespace(&mut self) {
        while matches!(self.buffer.front(), Some(ch) if ch.is_whitespace()) {
            let _: Option<char> = self.buffer.pop_front();
        }
    }
}

const fn is_sentence_punctuation(ch: char) -> bool {
    matches!(ch, '.' | '?' | '!' | '。' | '？' | '！')
}

const fn is_clause_punctuation(ch: char) -> bool {
    matches!(ch, ',' | ';' | ':' | '—' | '、' | '，' | '；' | '：')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Language;

    #[test]
    fn a_mixed_reply_splits_into_clauses_that_are_each_spoken_in_their_language() {
        let reply = "To ask where the station is, say this. 駅はどこですか。 Now you try.";
        let expected = [
            "To ask where the station is,",
            "say this.",
            "駅はどこですか。",
            "Now you try.",
        ];
        let split = |deltas: &[String]| {
            let mut splitter = ClauseSplitter::new(ClauseSplitterConfig::default())
                .expect("default config is valid");
            let mut clauses: Vec<String> = deltas
                .iter()
                .flat_map(|delta| splitter.push(delta))
                .collect();
            clauses.extend(splitter.finish());
            clauses
        };
        let characters: Vec<String> = reply.chars().map(String::from).collect();
        assert_eq!(split(&[reply.to_owned()]), expected);
        assert_eq!(split(&characters), expected);

        let inputs = [Language::English, Language::Japanese];
        assert_eq!(
            expected.map(|clause| Language::English.for_text(clause, &inputs)),
            [
                Language::English,
                Language::English,
                Language::Japanese,
                Language::English,
            ]
        );
    }

    #[test]
    fn constructor_validates_config_and_exposes_getter() {
        let invalid = ClauseSplitterConfig {
            min_first_clause_chars: 10,
            max_clause_chars: 5,
        };
        assert_eq!(
            ClauseSplitter::new(invalid).expect_err("invalid config must fail"),
            ConfigError::MinClauseExceedsMax { min: 10, max: 5 },
            "expected MinClauseExceedsMax"
        );

        let valid = ClauseSplitterConfig {
            min_first_clause_chars: 24,
            max_clause_chars: 160,
        };
        let splitter = ClauseSplitter::new(valid).expect("valid config must succeed");
        assert_eq!(splitter.config(), valid, "config getter must match");
    }

    #[test]
    fn first_clause_splits_immediately_on_sentence_punctuation() {
        for punct in ['.', '?', '!'] {
            let mut splitter = ClauseSplitter::new(ClauseSplitterConfig::default())
                .expect("default config is valid");
            let input = format!("   Hi{punct} next");
            let clauses = splitter.push(&input);
            assert_eq!(
                clauses,
                vec![format!("Hi{punct}")],
                "sentence punctuation {punct} must flush short first clause"
            );
            assert_eq!(
                splitter.finish(),
                Some("next".to_owned()),
                "trailing remainder flushes on finish"
            );
        }
    }

    #[test]
    fn first_clause_early_punctuation_obeys_min_first_clause_chars_boundary() {
        let cfg = ClauseSplitterConfig {
            min_first_clause_chars: 8,
            max_clause_chars: 40,
        };

        for punct in [',', ';', ':', '—'] {
            // N - 1 scalars (excluding leading whitespace): 7 chars ending in punct -> buffered.
            let mut splitter_n_minus_1 = ClauseSplitter::new(cfg).expect("valid clause config");
            let short = format!("   abcdef{punct}");
            assert!(
                splitter_n_minus_1.push(&short).is_empty(),
                "N - 1 chars with {punct} must stay buffered"
            );
            assert_eq!(
                splitter_n_minus_1.finish(),
                Some(format!("abcdef{punct}")),
                "finish flushes buffered N - 1 text"
            );

            // Exact N scalars (excluding leading whitespace): 8 chars ending in punct -> emitted.
            let mut splitter_n = ClauseSplitter::new(cfg).expect("valid clause config");
            let exact = format!("   abcdefg{punct} ");
            assert_eq!(
                splitter_n.push(&exact),
                vec![format!("abcdefg{punct}")],
                "exact N chars with {punct} must emit first clause"
            );

            // N + 1 scalars: 9 chars ending in punct -> emitted.
            let mut splitter_n_plus_1 = ClauseSplitter::new(cfg).expect("valid clause config");
            let longer = format!("abcdefgh{punct}");
            assert_eq!(
                splitter_n_plus_1.push(&longer),
                vec![longer],
                "N + 1 chars with {punct} must emit first clause"
            );
        }
    }

    #[test]
    fn subsequent_clauses_split_early_on_clause_punctuation() {
        let cfg = ClauseSplitterConfig {
            min_first_clause_chars: 24,
            max_clause_chars: 160,
        };
        let mut splitter = ClauseSplitter::new(cfg).expect("valid config");
        let clauses = splitter.push("Ready. Wait, ok; fine: go—now!");
        assert_eq!(
            clauses,
            vec![
                "Ready.".to_owned(),
                "Wait,".to_owned(),
                "ok;".to_owned(),
                "fine:".to_owned(),
                "go—".to_owned(),
                "now!".to_owned(),
            ],
            "subsequent clauses split on all sentence and clause punctuation below min_first_clause_chars"
        );
        assert_eq!(splitter.finish(), None, "empty buffer finishes with None");
    }

    #[test]
    fn full_width_sentence_marks_split_a_short_first_clause() {
        for punct in ['。', '？', '！'] {
            let mut splitter = ClauseSplitter::new(ClauseSplitterConfig::default())
                .expect("default config is valid");
            assert_eq!(
                splitter.push(&format!("はい{punct}次")),
                vec![format!("はい{punct}")],
                "sentence mark {punct} must flush short first clause"
            );
            assert_eq!(splitter.finish(), Some("次".to_owned()));
        }
    }

    #[test]
    fn full_width_clause_marks_obey_min_first_clause_chars_then_split_early() {
        let cfg = ClauseSplitterConfig {
            min_first_clause_chars: 8,
            max_clause_chars: 40,
        };
        for punct in ['、', '，', '；', '：'] {
            let mut short = ClauseSplitter::new(cfg).expect("valid clause config");
            assert!(
                short.push(&format!("あいうえおか{punct}")).is_empty(),
                "N - 1 chars with {punct} must stay buffered"
            );

            let mut exact = ClauseSplitter::new(cfg).expect("valid clause config");
            assert_eq!(
                exact.push(&format!("あいうえおかき{punct}")),
                vec![format!("あいうえおかき{punct}")],
                "exact N chars with {punct} must emit first clause"
            );
            assert_eq!(
                exact.push(&format!("く{punct}け")),
                vec![format!("く{punct}")],
                "later clauses split early on {punct}"
            );
            assert_eq!(exact.finish(), Some("け".to_owned()));
        }
    }

    #[test]
    fn max_clause_chars_splits_on_whitespace_and_utf8_boundaries() {
        let cfg = ClauseSplitterConfig {
            min_first_clause_chars: 4,
            max_clause_chars: 8,
        };

        // N - 1 chars (7): buffered.
        let mut s_under = ClauseSplitter::new(cfg).expect("valid config");
        assert!(
            s_under.push("ab cd e").is_empty(),
            "7 chars under max 8 stays buffered"
        );
        assert_eq!(
            s_under.finish(),
            Some("ab cd e".to_owned()),
            "finish flushes remaining 7 chars"
        );

        // N chars (8) with whitespace before cap: splits at whitespace boundary.
        let mut s_ws = ClauseSplitter::new(cfg).expect("valid config");
        assert_eq!(
            s_ws.push("café au lait"),
            vec!["café au".to_owned()],
            "8-char limit splits at last whitespace before cap without breaking multibyte café"
        );
        assert_eq!(
            s_ws.finish(),
            Some("lait".to_owned()),
            "remainder after whitespace split flushes cleanly"
        );

        // N + 1 multibyte chars with no whitespace: hard splits at max_clause_chars scalars.
        let mut s_no_ws = ClauseSplitter::new(cfg).expect("valid config");
        assert_eq!(
            s_no_ws.push("ééééééééé"),
            vec!["éééééééé".to_owned()],
            "unbroken multibyte run splits at exact 8 Unicode scalars"
        );
        assert_eq!(
            s_no_ws.finish(),
            Some("é".to_owned()),
            "ninth scalar remains for finish"
        );
    }

    #[test]
    fn finish_and_reset_restore_first_clause_mode() {
        let cfg = ClauseSplitterConfig {
            min_first_clause_chars: 12,
            max_clause_chars: 80,
        };
        let mut splitter = ClauseSplitter::new(cfg).expect("valid config");
        assert_eq!(
            splitter.push("First."),
            vec!["First.".to_owned()],
            "first clause emitted"
        );
        assert_eq!(
            splitter.push("   trailing   "),
            Vec::<String>::new(),
            "trailing text buffered"
        );
        assert_eq!(
            splitter.finish(),
            Some("trailing".to_owned()),
            "finish trims whitespace and returns remainder"
        );
        assert_eq!(
            splitter.push("   "),
            Vec::<String>::new(),
            "whitespace-only delta stays empty"
        );
        assert_eq!(
            splitter.finish(),
            None,
            "whitespace-only buffer finishes with None"
        );

        // After finish(), first-clause threshold applies again.
        assert!(
            splitter.push("short,").is_empty(),
            "after finish, short comma clause waits for min_first_clause_chars"
        );
        splitter.reset();
        assert_eq!(splitter.finish(), None, "reset discards buffered text");
        assert!(
            splitter.push("again,").is_empty(),
            "after reset, first-clause threshold applies"
        );
    }
}
