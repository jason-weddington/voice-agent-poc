//! Configuration and validation for `voice-core` sessions and clause splitting.

use core::fmt;

/// Error returned when a [`SessionConfig`] or [`ClauseSplitterConfig`] fails validation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ConfigError {
    /// A count or capacity field was zero.
    ZeroCount {
        /// Name of the invalid configuration field.
        field: &'static str,
    },
    /// A probability threshold was non-finite or outside `[0.0, 1.0]`.
    InvalidThreshold {
        /// Name of the invalid threshold field.
        field: &'static str,
        /// Rejected threshold value.
        value: f32,
    },
    /// Barge-in speech threshold was configured below the base VAD speech threshold.
    BargeInThresholdBelowVad {
        /// Configured barge-in threshold.
        barge_in: f32,
        /// Configured VAD speech threshold.
        vad: f32,
    },
    /// Barge-in duck frame count exceeded the barge-in confirmation frame count.
    BargeInDuckExceedsConfirm {
        /// Configured `barge_in_duck_frames`.
        duck: usize,
        /// Configured `barge_in_voiced_frames`.
        confirm: usize,
    },
    /// Minimum first-clause character count exceeded the maximum clause limit.
    MinClauseExceedsMax {
        /// Configured `min_first_clause_chars`.
        min: usize,
        /// Configured `max_clause_chars`.
        max: usize,
    },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::ZeroCount { field } => {
                write!(f, "configuration field `{field}` must be greater than zero")
            }
            Self::InvalidThreshold { field, value } => {
                write!(
                    f,
                    "configuration threshold `{field}` must be finite and within [0.0, 1.0], got {value}"
                )
            }
            Self::BargeInThresholdBelowVad { barge_in, vad } => {
                write!(
                    f,
                    "barge_in_speech_threshold ({barge_in}) must be >= vad_speech_threshold ({vad})"
                )
            }
            Self::BargeInDuckExceedsConfirm { duck, confirm } => {
                write!(
                    f,
                    "barge_in_duck_frames ({duck}) must be <= barge_in_voiced_frames ({confirm})"
                )
            }
            Self::MinClauseExceedsMax { min, max } => {
                write!(
                    f,
                    "min_first_clause_chars ({min}) must be <= max_clause_chars ({max})"
                )
            }
        }
    }
}

impl core::error::Error for ConfigError {}

/// Tuning parameters for [`crate::ClauseSplitter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClauseSplitterConfig {
    /// Minimum Unicode scalar values (excluding leading whitespace) before early clause punctuation splits the first clause.
    pub min_first_clause_chars: usize,
    /// Hard maximum Unicode scalar values buffered before forcing a clause split.
    pub max_clause_chars: usize,
}

impl ClauseSplitterConfig {
    /// Validates clause splitter bounds.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::ZeroCount`] if either limit is zero, or
    /// [`ConfigError::MinClauseExceedsMax`] when `min_first_clause_chars > max_clause_chars`.
    pub const fn validate(&self) -> Result<(), ConfigError> {
        if self.min_first_clause_chars == 0 {
            return Err(ConfigError::ZeroCount {
                field: "clause.min_first_clause_chars",
            });
        }
        if self.max_clause_chars == 0 {
            return Err(ConfigError::ZeroCount {
                field: "clause.max_clause_chars",
            });
        }
        if self.min_first_clause_chars > self.max_clause_chars {
            return Err(ConfigError::MinClauseExceedsMax {
                min: self.min_first_clause_chars,
                max: self.max_clause_chars,
            });
        }
        Ok(())
    }
}

impl Default for ClauseSplitterConfig {
    fn default() -> Self {
        Self {
            min_first_clause_chars: 24,
            max_clause_chars: 160,
        }
    }
}

/// Configuration for [`crate::Session`], including VAD framing, hysteresis, barge-in, history, and clause splitting.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SessionConfig {
    /// Expected mono capture sample rate in hertz.
    pub sample_rate_hz: u32,
    /// Number of mono PCM samples per incoming VAD frame.
    pub frame_samples: usize,
    /// Rolling pre-roll ring size in frames preserved ahead of speech onset.
    pub pre_roll_frames: usize,
    /// Consecutive voiced frames required to transition from `Idle` to `UserSpeaking`.
    pub onset_voiced_frames: usize,
    /// Consecutive non-voiced frames required to commit a user utterance.
    pub silence_hysteresis_frames: usize,
    /// Consecutive voiced frames while speaking before playback ducks for potential barge-in.
    pub barge_in_duck_frames: usize,
    /// Consecutive voiced frames required to interrupt an active turn via barge-in.
    pub barge_in_voiced_frames: usize,
    /// Minimum finite speech probability treated as voiced during `Idle` and `UserSpeaking`.
    pub vad_speech_threshold: f32,
    /// Minimum finite speech probability treated as voiced for barge-in during active turns.
    pub barge_in_speech_threshold: f32,
    /// Maximum complete `(User, Assistant)` exchanges retained in [`crate::ConversationHistory`].
    pub max_history_turns: usize,
    /// Embedded clause splitter configuration.
    pub clause: ClauseSplitterConfig,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            sample_rate_hz: 16_000,
            frame_samples: 512,
            pre_roll_frames: 10,
            onset_voiced_frames: 2,
            silence_hysteresis_frames: 9,
            barge_in_duck_frames: 3,
            barge_in_voiced_frames: 7,
            vad_speech_threshold: 0.5,
            barge_in_speech_threshold: 0.7,
            max_history_turns: 10,
            clause: ClauseSplitterConfig::default(),
        }
    }
}

const fn validate_nonzero_usize(field: &'static str, value: usize) -> Result<(), ConfigError> {
    if value == 0 {
        return Err(ConfigError::ZeroCount { field });
    }
    Ok(())
}

fn validate_threshold(field: &'static str, value: f32) -> Result<(), ConfigError> {
    if !(0.0..=1.0).contains(&value) {
        return Err(ConfigError::InvalidThreshold { field, value });
    }
    Ok(())
}

impl SessionConfig {
    /// Validates all fields of this [`SessionConfig`] and its embedded [`ClauseSplitterConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] when any count is zero, any threshold is non-finite or outside
    /// `[0.0, 1.0]`, `barge_in_duck_frames > barge_in_voiced_frames`,
    /// `barge_in_speech_threshold < vad_speech_threshold`, or `clause` is invalid.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.sample_rate_hz == 0 {
            return Err(ConfigError::ZeroCount {
                field: "sample_rate_hz",
            });
        }
        validate_nonzero_usize("frame_samples", self.frame_samples)?;
        validate_nonzero_usize("pre_roll_frames", self.pre_roll_frames)?;
        validate_nonzero_usize("onset_voiced_frames", self.onset_voiced_frames)?;
        validate_nonzero_usize("silence_hysteresis_frames", self.silence_hysteresis_frames)?;
        validate_nonzero_usize("barge_in_duck_frames", self.barge_in_duck_frames)?;
        validate_nonzero_usize("barge_in_voiced_frames", self.barge_in_voiced_frames)?;
        validate_nonzero_usize("max_history_turns", self.max_history_turns)?;

        if self.barge_in_duck_frames > self.barge_in_voiced_frames {
            return Err(ConfigError::BargeInDuckExceedsConfirm {
                duck: self.barge_in_duck_frames,
                confirm: self.barge_in_voiced_frames,
            });
        }

        validate_threshold("vad_speech_threshold", self.vad_speech_threshold)?;
        validate_threshold("barge_in_speech_threshold", self.barge_in_speech_threshold)?;

        if self.barge_in_speech_threshold < self.vad_speech_threshold {
            return Err(ConfigError::BargeInThresholdBelowVad {
                barge_in: self.barge_in_speech_threshold,
                vad: self.vad_speech_threshold,
            });
        }

        self.clause.validate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_phase1_spec_and_validate() {
        let cfg = SessionConfig::default();
        assert_eq!(cfg.sample_rate_hz, 16_000, "default sample_rate_hz");
        assert_eq!(cfg.frame_samples, 512, "default frame_samples");
        assert_eq!(cfg.pre_roll_frames, 10, "default pre_roll_frames");
        assert_eq!(cfg.onset_voiced_frames, 2, "default onset_voiced_frames");
        assert_eq!(
            cfg.silence_hysteresis_frames, 9,
            "default silence_hysteresis_frames"
        );
        assert_eq!(cfg.barge_in_duck_frames, 3, "default barge_in_duck_frames");
        assert_eq!(
            cfg.barge_in_voiced_frames, 7,
            "default barge_in_voiced_frames"
        );
        assert_eq!(
            cfg.vad_speech_threshold.to_bits(),
            0.5_f32.to_bits(),
            "default vad_speech_threshold"
        );
        assert_eq!(
            cfg.barge_in_speech_threshold.to_bits(),
            0.7_f32.to_bits(),
            "default barge_in_speech_threshold"
        );
        assert_eq!(cfg.max_history_turns, 10, "default max_history_turns");
        assert_eq!(
            cfg.clause.min_first_clause_chars, 24,
            "default min_first_clause_chars"
        );
        assert_eq!(cfg.clause.max_clause_chars, 160, "default max_clause_chars");
        assert!(cfg.validate().is_ok(), "default config must validate");
    }

    #[test]
    fn zero_counts_are_rejected_with_field_names() {
        type ZeroCase = (&'static str, fn(&mut SessionConfig));
        let zero_cases: [ZeroCase; 10] = [
            ("sample_rate_hz", |c| c.sample_rate_hz = 0),
            ("frame_samples", |c| c.frame_samples = 0),
            ("pre_roll_frames", |c| c.pre_roll_frames = 0),
            ("onset_voiced_frames", |c| c.onset_voiced_frames = 0),
            ("silence_hysteresis_frames", |c| {
                c.silence_hysteresis_frames = 0;
            }),
            ("barge_in_duck_frames", |c| c.barge_in_duck_frames = 0),
            ("barge_in_voiced_frames", |c| c.barge_in_voiced_frames = 0),
            ("max_history_turns", |c| c.max_history_turns = 0),
            ("clause.min_first_clause_chars", |c| {
                c.clause.min_first_clause_chars = 0;
            }),
            ("clause.max_clause_chars", |c| c.clause.max_clause_chars = 0),
        ];

        for (expected_field, mutate) in zero_cases {
            let mut cfg = SessionConfig::default();
            mutate(&mut cfg);
            let err = cfg
                .validate()
                .expect_err("zero count must fail configuration validation");
            assert_eq!(
                err,
                ConfigError::ZeroCount {
                    field: expected_field
                },
                "expected ZeroCount for {expected_field}"
            );
            assert!(
                err.to_string().contains(expected_field),
                "Display should include field name {expected_field}"
            );
        }
    }

    #[test]
    fn thresholds_reject_non_finite_and_out_of_range_values() {
        for bad in [
            -0.01_f32,
            1.01_f32,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
        ] {
            let vad_cfg = SessionConfig {
                vad_speech_threshold: bad,
                ..SessionConfig::default()
            };
            let vad_err = vad_cfg
                .validate()
                .expect_err("bad vad_speech_threshold must fail");
            assert!(
                matches!(
                    vad_err,
                    ConfigError::InvalidThreshold {
                        field: "vad_speech_threshold",
                        ..
                    }
                ),
                "expected InvalidThreshold for vad_speech_threshold on {bad:?}"
            );
            assert!(
                vad_err.to_string().contains("vad_speech_threshold"),
                "Display should include vad_speech_threshold"
            );

            let barge_cfg = SessionConfig {
                barge_in_speech_threshold: bad,
                ..SessionConfig::default()
            };
            let barge_err = barge_cfg
                .validate()
                .expect_err("bad barge_in_speech_threshold must fail");
            assert!(
                matches!(
                    barge_err,
                    ConfigError::InvalidThreshold {
                        field: "barge_in_speech_threshold",
                        ..
                    }
                ),
                "expected InvalidThreshold for barge_in_speech_threshold on {bad:?}"
            );
        }
    }

    #[test]
    fn boundary_valid_and_relational_errors_behave_as_specified() {
        let mut boundary_ok = SessionConfig {
            vad_speech_threshold: 0.0,
            barge_in_speech_threshold: 0.0,
            ..SessionConfig::default()
        };
        assert!(boundary_ok.validate().is_ok(), "0.0 thresholds are valid");

        boundary_ok.vad_speech_threshold = 1.0;
        boundary_ok.barge_in_speech_threshold = 1.0;
        boundary_ok.barge_in_duck_frames = boundary_ok.barge_in_voiced_frames;
        boundary_ok.clause.min_first_clause_chars = boundary_ok.clause.max_clause_chars;
        assert!(
            boundary_ok.validate().is_ok(),
            "1.0 thresholds, duck == confirm, and min == max are valid"
        );

        let duck_exceeds = SessionConfig {
            barge_in_duck_frames: 8,
            barge_in_voiced_frames: 7,
            ..SessionConfig::default()
        };
        let err_duck = duck_exceeds
            .validate()
            .expect_err("barge_in_duck_frames > barge_in_voiced_frames must fail");
        assert_eq!(
            err_duck,
            ConfigError::BargeInDuckExceedsConfirm {
                duck: 8,
                confirm: 7,
            },
            "expected BargeInDuckExceedsConfirm"
        );
        assert!(
            err_duck.to_string().contains("barge_in_duck_frames"),
            "Display should explain barge_in_duck_frames relationship"
        );

        let barge_below = SessionConfig {
            vad_speech_threshold: 0.6,
            barge_in_speech_threshold: 0.59,
            ..SessionConfig::default()
        };
        let err_barge = barge_below
            .validate()
            .expect_err("barge_in below vad must fail");
        assert_eq!(
            err_barge,
            ConfigError::BargeInThresholdBelowVad {
                barge_in: 0.59,
                vad: 0.6,
            },
            "expected BargeInThresholdBelowVad"
        );
        assert!(
            err_barge.to_string().contains("barge_in_speech_threshold"),
            "Display should explain barge_in_speech_threshold relationship"
        );

        let mut clause_inverted = SessionConfig::default();
        clause_inverted.clause.min_first_clause_chars = 161;
        clause_inverted.clause.max_clause_chars = 160;
        let err_clause = clause_inverted
            .validate()
            .expect_err("min > max clause chars must fail");
        assert_eq!(
            err_clause,
            ConfigError::MinClauseExceedsMax { min: 161, max: 160 },
            "expected MinClauseExceedsMax"
        );
        assert!(
            err_clause.to_string().contains("min_first_clause_chars"),
            "Display should include min_first_clause_chars"
        );
    }
}
