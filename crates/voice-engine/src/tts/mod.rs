//! In-process Qwen3 speech configuration and synthesis.

use voice_core::ports::PortError;

mod checkpoints;
pub use checkpoints::{TtsCheckpoint, list_tts_checkpoints};
#[cfg(target_os = "macos")]
mod model;
#[cfg(target_os = "macos")]
mod native;
#[cfg(target_os = "macos")]
pub use native::NativeQwen3Tts;

/// Canonical Hugging Face / MLX model identifier for `Qwen3-TTS` 1.7B `CustomVoice`.
pub const DEFAULT_QWEN3_1_7B_MODEL: &str = "mlx-community/Qwen3-TTS-12Hz-1.7B-CustomVoice-8bit";

/// Canonical Hugging Face / MLX model identifier for `Qwen3-TTS` 0.6B `CustomVoice`.
pub const DEFAULT_QWEN3_0_6B_MODEL: &str = "mlx-community/Qwen3-TTS-12Hz-0.6B-CustomVoice-8bit";

/// Default `Qwen3-TTS` speaker name.
pub const DEFAULT_QWEN3_VOICE: &str = "ryan";

/// Default `Qwen3-TTS` language name.
pub const DEFAULT_QWEN3_LANG_CODE: &str = "English";

/// Resolved preset defaults for a supported Apache 2.0 / MIT MLX TTS model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TtsModelPreset {
    /// Canonical short CLI alias for this preset.
    pub alias: &'static str,
    /// Canonical Hugging Face / MLX model identifier.
    pub model_id: &'static str,
    /// Default `--voice` for the model.
    pub default_voice: Option<&'static str>,
    /// Default `--lang-code` for the model.
    pub default_lang_code: Option<&'static str>,
}

/// Resolves a case-insensitive preset alias (`qwen3`, `qwen3-1.7b`, `qwen3-0.6b`) or canonical preset repository ID to its [`TtsModelPreset`].
#[must_use]
pub fn resolve_tts_preset(model: &str) -> Option<TtsModelPreset> {
    let trimmed = model.trim();
    if trimmed.eq_ignore_ascii_case("qwen3")
        || trimmed.eq_ignore_ascii_case("qwen3-1.7b")
        || trimmed.eq_ignore_ascii_case(DEFAULT_QWEN3_1_7B_MODEL)
    {
        return Some(TtsModelPreset {
            alias: "qwen3-1.7b",
            model_id: DEFAULT_QWEN3_1_7B_MODEL,
            default_voice: Some(DEFAULT_QWEN3_VOICE),
            default_lang_code: Some(DEFAULT_QWEN3_LANG_CODE),
        });
    }
    if trimmed.eq_ignore_ascii_case("qwen3-0.6b")
        || trimmed.eq_ignore_ascii_case(DEFAULT_QWEN3_0_6B_MODEL)
    {
        return Some(TtsModelPreset {
            alias: "qwen3-0.6b",
            model_id: DEFAULT_QWEN3_0_6B_MODEL,
            default_voice: Some(DEFAULT_QWEN3_VOICE),
            default_lang_code: Some(DEFAULT_QWEN3_LANG_CODE),
        });
    }
    None
}

/// Native Qwen3 checkpoint and speech settings.
#[derive(Debug, Clone, PartialEq)]
pub struct MlxTtsConfig {
    /// Local checkpoint directory or Hugging Face repository ID.
    pub model: String,
    /// Optional explicit speaker.
    pub voice: Option<String>,
    /// Preset language metadata. Native synthesis uses English.
    pub lang_code: Option<String>,
    /// Optional natural-language delivery instruction.
    pub instruct: Option<String>,
}

impl Default for MlxTtsConfig {
    fn default() -> Self {
        Self::for_model("qwen3", None)
    }
}
impl MlxTtsConfig {
    /// Builds a configuration for `model`, resolving known preset aliases/canonical IDs and
    /// applying an optional explicit `voice_override`. Unknown Hugging Face IDs are kept
    /// verbatim with `voice: None` (unless overridden) and `lang_code: None`.
    #[must_use]
    pub fn for_model(model: &str, voice_override: Option<&str>) -> Self {
        if let Some(preset) = resolve_tts_preset(model) {
            return Self {
                model: preset.model_id.to_owned(),
                voice: voice_override
                    .map(str::to_owned)
                    .or_else(|| preset.default_voice.map(str::to_owned)),
                lang_code: preset.default_lang_code.map(str::to_owned),
                instruct: None,
            };
        }
        Self {
            model: model.to_owned(),
            voice: voice_override.map(str::to_owned),
            lang_code: None,
            instruct: None,
        }
    }

    /// Validates that the model and any supplied options are nonblank.
    ///
    /// # Errors
    ///
    /// Returns a failed port error for blank values.
    pub fn validate(&self) -> Result<(), PortError> {
        for (name, value) in [
            ("model", Some(self.model.as_str())),
            ("voice", self.voice.as_deref()),
            ("lang_code", self.lang_code.as_deref()),
            ("instruct", self.instruct.as_deref()),
        ] {
            if value.is_some_and(|value| value.trim().is_empty()) {
                return Err(PortError::Failed(format!(
                    "MlxTtsConfig {name} must not be blank"
                )));
            }
        }
        Ok(())
    }
}
