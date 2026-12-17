//! Full-duplex audio capture, `sonora-aec3` echo cancellation, and atomic barge-in playback.

pub mod aec;
pub mod cpal_duplex;
pub mod pipeline;
pub mod playback;
pub mod resampler;

pub use aec::{AEC_FRAME_SAMPLES, AEC_SAMPLE_RATE_HZ, AecProcessor};
pub use cpal_duplex::{CpalCapture, CpalDuplexAudio, CpalPlayback};
pub use pipeline::{
    CaptureWriter, DuplexCapture, DuplexPipeline, DuplexPipelineParts, DuplexPlayback,
    DuplexStreamFormat,
};
pub use playback::{
    DEFAULT_DUCK_GAIN, DEFAULT_DUCK_RAMP_MS, DEFAULT_FADE_MS, DEFAULT_YIELD_FADE_MS,
    PlaybackRenderer, PlaybackShared, PlaybackWriter, TaggedSample,
};
pub use resampler::{
    CAPTURE_TARGET_SAMPLE_RATE_HZ, CaptureResampler, DEFAULT_TTS_SAMPLE_RATE_HZ, MonoResampler,
    PlaybackResampler,
};
use voice_core::ports::PortError;

/// Configuration for [`DuplexPipeline`] and [`CpalDuplexAudio`] ring buffers and fade-out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DuplexAudioConfig {
    /// Initial expected TTS mono input sample rate in hertz (default: 24 kHz).
    pub default_tts_sample_rate_hz: u32,
    /// Capture ring buffer capacity in milliseconds (default: 500 ms).
    pub capture_ring_ms: u32,
    /// Playback ring buffer capacity in milliseconds (default: 2000 ms).
    pub playback_ring_ms: u32,
    /// Render-reference ring buffer capacity in milliseconds (default: 500 ms).
    pub reference_ring_ms: u32,
    /// Linear fade-out duration in milliseconds applied on barge-in flush (default: 5 ms).
    pub barge_in_fade_ms: u16,
    /// Soft yield fade-out duration in milliseconds over queued audio on barge-in (default: 160 ms).
    pub yield_fade_ms: u16,
}

impl DuplexAudioConfig {
    /// Validates ring capacities and default sample rates.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if `default_tts_sample_rate_hz` or any ring duration is zero.
    pub fn validate(&self) -> Result<(), PortError> {
        if self.default_tts_sample_rate_hz == 0 {
            return Err(PortError::Failed(
                "default_tts_sample_rate_hz must be positive".to_owned(),
            ));
        }
        if self.capture_ring_ms == 0 || self.playback_ring_ms == 0 || self.reference_ring_ms == 0 {
            return Err(PortError::Failed(
                "audio ring buffer durations must be positive".to_owned(),
            ));
        }
        Ok(())
    }
}

impl Default for DuplexAudioConfig {
    fn default() -> Self {
        Self {
            default_tts_sample_rate_hz: DEFAULT_TTS_SAMPLE_RATE_HZ,
            capture_ring_ms: 500,
            playback_ring_ms: 2_000,
            reference_ring_ms: 500,
            barge_in_fade_ms: DEFAULT_FADE_MS,
            yield_fade_ms: DEFAULT_YIELD_FADE_MS,
        }
    }
}
