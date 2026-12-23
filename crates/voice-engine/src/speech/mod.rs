//! Streaming Silero VAD, local Metal ASR (Parakeet TDT 0.6B v3, or Qwen3-ASR 1.7B for Chinese,
//! Japanese, Korean and any session with two input languages), pinned artifact verification, and
//! third-party speech attribution built on `scriber-core` and `scriber-engine`.

pub mod asr;
pub mod models;
mod native;
pub mod vad;

pub use asr::{SPEECH_SAMPLE_RATE_HZ, SpeechTranscriber};
pub use models::{
    ArtifactSpec, InstallOutcome, PARAKEET_MODEL, SILERO_VAD_BYTES, SILERO_VAD_FILENAME,
    SILERO_VAD_LICENSE, SILERO_VAD_NAME, SILERO_VAD_SHA256, SILERO_VAD_URL, download_recognizer,
    ensure_artifact, ensure_artifact_with, ensure_parakeet, ensure_silero_vad, parakeet_source,
    parakeet_spec, recognizer_download_size, recognizer_for, silero_vad_source, silero_vad_spec,
    verify_model_artifact, verify_parakeet, verify_silero_vad,
};
pub use scriber_core::download::Source;
pub use scriber_core::speech::SpeechModel;
pub use scriber_engine::{DeviceBackend, DeviceSelection, ModelInstallState};
pub use vad::SileroVad;

/// Third-party attribution line for Silero VAD v6.2.0 (`MIT` license).
pub const SILERO_VAD_CREDIT: &str =
    "- Silero VAD v6.2.0 — Silero Team (ggml-silero-v6.2.0.bin), MIT.";

/// Returns combined third-party speech attribution incorporating
/// [`scriber_core::speech::about_credits`] (including Parakeet TDT 0.6B v3 `CC-BY-4.0`)
/// alongside Silero VAD v6.2.0 (`MIT`) attribution.
#[must_use]
pub fn speech_credits() -> String {
    format!(
        "{}\n\nVoice Activity Detection\n{SILERO_VAD_CREDIT}",
        scriber_core::speech::about_credits()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speech_credits_includes_parakeet_and_silero_attributions() {
        let credits = speech_credits();
        assert!(
            credits.contains(scriber_core::speech::about_credits()),
            "speech_credits must incorporate scriber_core::speech::about_credits()"
        );
        assert!(
            credits.contains("Parakeet TDT 0.6B v3") && credits.contains("CC-BY-4.0"),
            "speech_credits must include Parakeet TDT 0.6B v3 CC-BY-4.0 attribution"
        );
        assert!(
            credits.contains("Silero VAD v6.2.0") && credits.contains("MIT"),
            "speech_credits must include Silero VAD v6.2.0 MIT attribution"
        );
    }
}
