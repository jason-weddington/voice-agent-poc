//! Pure-Rust acoustic echo cancellation wrapper over `sonora-aec3`.

use sonora_aec3::block::Block;
use sonora_aec3::block_framer::BlockFramer;
use sonora_aec3::block_processor::{BlockProcessor, BlockProcessorMetricsOutput};
use sonora_aec3::common::{FRAME_SIZE, SUB_FRAME_LENGTH};
use sonora_aec3::config::EchoCanceller3Config;
use sonora_aec3::frame_blocker::FrameBlocker;

/// Fixed sample rate in hertz for mono AEC3 processing.
pub const AEC_SAMPLE_RATE_HZ: u32 = 16_000;

/// Number of samples in one 10 ms 16 kHz mono AEC frame (160 samples = two 80-sample sub-frames).
pub const AEC_FRAME_SAMPLES: usize = FRAME_SIZE;

const AEC_SUB_FRAME_SAMPLES: usize = SUB_FRAME_LENGTH;
const WEBRTC_PCM_SCALE: f32 = 32_768.0;
const INV_WEBRTC_PCM_SCALE: f32 = 1.0 / WEBRTC_PCM_SCALE;
const SATURATION_THRESHOLD: f32 = 0.999;

fn scale_to_webrtc(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-1.0, 1.0) * WEBRTC_PCM_SCALE
    } else {
        0.0
    }
}

fn scale_from_webrtc(sample: f32) -> f32 {
    let scaled = sample * INV_WEBRTC_PCM_SCALE;
    if scaled.is_finite() {
        scaled.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

fn make_sub_frame_buf() -> Vec<Vec<Vec<f32>>> {
    vec![vec![vec![0.0_f32; AEC_SUB_FRAME_SAMPLES]]]
}

/// 10 ms (160-sample) 16 kHz mono acoustic echo canceller backed by `sonora-aec3`.
///
/// Scales normalized `[-1.0, 1.0]` f32 audio into WebRTC's `[-32768.0, 32768.0]`
/// float domain and bridges 80-sample sub-frames to 64-sample `BlockProcessor`
/// blocks without heap allocations during steady-state frame processing.
#[derive(Debug)]
pub struct AecProcessor {
    config: EchoCanceller3Config,
    block_processor: BlockProcessor,
    render_blocker: FrameBlocker,
    capture_blocker: FrameBlocker,
    output_framer: BlockFramer,
    render_sub_frame: Vec<Vec<Vec<f32>>>,
    capture_sub_frame: Vec<Vec<Vec<f32>>>,
    output_sub_frame: Vec<Vec<Vec<f32>>>,
    render_block: Block,
    capture_block: Block,
}

impl AecProcessor {
    /// Creates an AEC processor with validated default [`EchoCanceller3Config`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(&EchoCanceller3Config::default())
    }

    /// Creates an AEC processor from a custom [`EchoCanceller3Config`] (validated on construction).
    #[must_use]
    pub fn with_config(config: &EchoCanceller3Config) -> Self {
        let mut validated = config.clone();
        let _: bool = validated.validate();
        let rate = usize::try_from(AEC_SAMPLE_RATE_HZ).unwrap_or(16_000);
        Self {
            block_processor: BlockProcessor::new(&validated, rate, 1, 1),
            config: validated,
            render_blocker: FrameBlocker::new(1, 1),
            capture_blocker: FrameBlocker::new(1, 1),
            output_framer: BlockFramer::new(1, 1),
            render_sub_frame: make_sub_frame_buf(),
            capture_sub_frame: make_sub_frame_buf(),
            output_sub_frame: make_sub_frame_buf(),
            render_block: Block::new(1, 1),
            capture_block: Block::new(1, 1),
        }
    }

    /// Feeds one 10 ms (160-sample) 16 kHz mono render-reference frame into AEC3.
    pub fn analyze_render_frame(&mut self, render_10ms: &[f32; AEC_FRAME_SAMPLES]) {
        for sub_frame in render_10ms.as_chunks::<AEC_SUB_FRAME_SAMPLES>().0 {
            if let Some(dst) = self
                .render_sub_frame
                .first_mut()
                .and_then(|band| band.first_mut())
            {
                for (out, &sample) in dst.iter_mut().zip(sub_frame.iter()) {
                    *out = scale_to_webrtc(sample);
                }
            }
            self.render_blocker
                .insert_owned_sub_frame_and_extract_block(
                    &self.render_sub_frame,
                    &mut self.render_block,
                );
            self.block_processor.buffer_render(&self.render_block);

            if self.render_blocker.is_block_available() {
                self.render_blocker.extract_block(&mut self.render_block);
                self.block_processor.buffer_render(&self.render_block);
            }
        }
    }

    /// Cancels echo from one 10 ms (160-sample) 16 kHz mono capture frame into `out_10ms`.
    pub fn process_capture_frame(
        &mut self,
        capture_10ms: &[f32; AEC_FRAME_SAMPLES],
        out_10ms: &mut [f32; AEC_FRAME_SAMPLES],
    ) {
        let capture_saturation = capture_10ms
            .iter()
            .any(|&sample| !sample.is_finite() || sample.abs() >= SATURATION_THRESHOLD);

        for (cap_sub, out_sub) in capture_10ms
            .as_chunks::<AEC_SUB_FRAME_SAMPLES>()
            .0
            .iter()
            .zip(
                out_10ms
                    .as_chunks_mut::<AEC_SUB_FRAME_SAMPLES>()
                    .0
                    .iter_mut(),
            )
        {
            if let Some(dst) = self
                .capture_sub_frame
                .first_mut()
                .and_then(|band| band.first_mut())
            {
                for (out, &sample) in dst.iter_mut().zip(cap_sub.iter()) {
                    *out = scale_to_webrtc(sample);
                }
            }

            self.capture_blocker
                .insert_owned_sub_frame_and_extract_block(
                    &self.capture_sub_frame,
                    &mut self.capture_block,
                );
            self.block_processor.process_capture(
                false,
                capture_saturation,
                None,
                &mut self.capture_block,
            );
            self.output_framer.insert_block_and_extract_sub_frame(
                &self.capture_block,
                &mut self.output_sub_frame,
            );

            if self.capture_blocker.is_block_available() {
                self.capture_blocker.extract_block(&mut self.capture_block);
                self.block_processor.process_capture(
                    false,
                    capture_saturation,
                    None,
                    &mut self.capture_block,
                );
                self.output_framer.insert_block(&self.capture_block);
            }

            if let Some(src) = self.output_sub_frame.first().and_then(|band| band.first()) {
                for (dst, &sample) in out_sub.iter_mut().zip(src.iter()) {
                    *dst = scale_from_webrtc(sample);
                }
            }
        }
    }

    /// Analyzes a 10 ms render frame and processes the paired 10 ms capture frame in place into `out_10ms`.
    pub fn process_frame(
        &mut self,
        render_10ms: &[f32; AEC_FRAME_SAMPLES],
        capture_10ms: &[f32; AEC_FRAME_SAMPLES],
        out_10ms: &mut [f32; AEC_FRAME_SAMPLES],
    ) {
        self.analyze_render_frame(render_10ms);
        self.process_capture_frame(capture_10ms, out_10ms);
    }

    /// Provides an external audio buffer delay hint in milliseconds to `BlockProcessor`.
    pub fn set_audio_buffer_delay(&mut self, delay_ms: i32) {
        self.block_processor.set_audio_buffer_delay(delay_ms);
    }

    /// Returns the latest echo return loss and delay metrics from `BlockProcessor`.
    #[must_use]
    pub fn metrics(&self) -> BlockProcessorMetricsOutput {
        self.block_processor.get_metrics()
    }

    /// Resets internal filter, delay estimator, and blocker/framer state.
    pub fn reset(&mut self) {
        let rate = usize::try_from(AEC_SAMPLE_RATE_HZ).unwrap_or(16_000);
        self.block_processor = BlockProcessor::new(&self.config, rate, 1, 1);
        self.render_blocker = FrameBlocker::new(1, 1);
        self.capture_blocker = FrameBlocker::new(1, 1);
        self.output_framer = BlockFramer::new(1, 1);
        self.render_block = Block::new(1, 1);
        self.capture_block = Block::new(1, 1);
    }
}

impl Default for AecProcessor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    struct Xorshift64(u64);

    impl Xorshift64 {
        fn new(seed: u64) -> Self {
            Self(seed.max(1))
        }

        fn next_unit_f32(&mut self, amplitude: f32) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            let bits = u16::try_from(self.0 & 0xFFFF).expect("masked to 16 bits");
            let norm = (f32::from(bits) / f32::from(u16::MAX)) * 2.0 - 1.0;
            norm * amplitude
        }
    }

    fn energy(samples: &[f32]) -> f64 {
        samples
            .iter()
            .map(|&s| {
                let v = f64::from(s);
                v * v
            })
            .sum()
    }

    #[test]
    fn delayed_echo_attenuation_exceeds_15_db() {
        let mut aec = AecProcessor::new();
        let mut rng = Xorshift64::new(0xDEAD_BEEF_CAFE_BABE);
        let delay_samples = 240_usize; // 15 ms acoustic delay
        let mut delay_line = VecDeque::from(vec![0.0_f32; delay_samples]);

        let mut render = [0.0_f32; AEC_FRAME_SAMPLES];
        let mut capture = [0.0_f32; AEC_FRAME_SAMPLES];
        let mut output = [0.0_f32; AEC_FRAME_SAMPLES];

        let mut echo_energy = 0.0_f64;
        let mut residual_energy = 0.0_f64;

        for frame_idx in 0..400_usize {
            for (r, c) in render.iter_mut().zip(capture.iter_mut()) {
                let far = rng.next_unit_f32(0.4);
                *r = far;
                delay_line.push_back(far);
                let delayed = delay_line.pop_front().unwrap_or(0.0);
                *c = delayed * 0.6;
            }

            aec.process_frame(&render, &capture, &mut output);

            if frame_idx >= 250 {
                echo_energy += energy(&capture);
                residual_energy += energy(&output);
            }
        }

        assert!(echo_energy > 0.0, "synthetic echo must have energy");
        let attenuation_db = 10.0 * (echo_energy / residual_energy.max(1e-12)).log10();
        assert!(
            attenuation_db >= 15.0,
            "expected >= 15 dB echo attenuation, got {attenuation_db:.2} dB (echo={echo_energy}, out={residual_energy})"
        );
    }

    #[test]
    fn near_end_speech_energy_is_preserved_alone_and_during_double_talk() {
        // 1. Silent far-end + near-end speech-like tones.
        let mut aec = AecProcessor::default();
        let silent_render = [0.0_f32; AEC_FRAME_SAMPLES];
        let mut capture = [0.0_f32; AEC_FRAME_SAMPLES];
        let mut output = [0.0_f32; AEC_FRAME_SAMPLES];

        let mut near_energy = 0.0_f64;
        let mut out_energy = 0.0_f64;
        let mut sample_idx = 0_u32;

        for frame_idx in 0..100_usize {
            for c in &mut capture {
                let wrapped =
                    u16::try_from(sample_idx.checked_rem(AEC_SAMPLE_RATE_HZ).unwrap_or(0))
                        .expect("wrapped index fits u16");
                let t = f32::from(wrapped) / 16_000.0_f32;
                let near = 0.20 * (core::f32::consts::TAU * 320.0 * t).sin()
                    + 0.15 * (core::f32::consts::TAU * 780.0 * t).sin()
                    + 0.10 * (core::f32::consts::TAU * 1350.0 * t).sin();
                *c = near;
                sample_idx = sample_idx.saturating_add(1);
            }
            aec.process_frame(&silent_render, &capture, &mut output);
            if frame_idx >= 10 {
                near_energy += energy(&capture);
                out_energy += energy(&output);
            }
        }

        let preserved_ratio = out_energy / near_energy.max(1e-12);
        assert!(
            preserved_ratio >= 0.70,
            "near-end energy ratio with silent far-end too low: {preserved_ratio:.3}"
        );

        // 2. Converged echo + near-end double-talk.
        aec.reset();
        aec.set_audio_buffer_delay(10);
        let mut rng = Xorshift64::new(0x1234_5678_9ABC_DEF0);
        let mut delay_line = VecDeque::from(vec![0.0_f32; 160]);
        let mut render = [0.0_f32; AEC_FRAME_SAMPLES];

        let mut dt_near_energy = 0.0_f64;
        let mut dt_out_energy = 0.0_f64;

        for frame_idx in 0..400_usize {
            let mut near_frame = [0.0_f32; AEC_FRAME_SAMPLES];
            for ((r, c), near_slot) in render
                .iter_mut()
                .zip(capture.iter_mut())
                .zip(near_frame.iter_mut())
            {
                let far = rng.next_unit_f32(0.35);
                *r = far;
                delay_line.push_back(far);
                let echo = delay_line.pop_front().unwrap_or(0.0) * 0.5;
                let near = if frame_idx >= 300 {
                    let wrapped =
                        u16::try_from(sample_idx.checked_rem(AEC_SAMPLE_RATE_HZ).unwrap_or(0))
                            .expect("wrapped index fits u16");
                    let t = f32::from(wrapped) / 16_000.0_f32;
                    let s = 0.30 * (core::f32::consts::TAU * 480.0 * t).sin();
                    sample_idx = sample_idx.saturating_add(1);
                    s
                } else {
                    0.0
                };
                *near_slot = near;
                *c = echo + near;
            }

            aec.process_frame(&render, &capture, &mut output);
            if frame_idx >= 320 {
                dt_near_energy += energy(&near_frame);
                dt_out_energy += energy(&output);
            }
        }

        let dt_ratio = dt_out_energy / dt_near_energy.max(1e-12);
        assert!(
            (0.45..=1.35).contains(&dt_ratio),
            "double-talk near-end energy preservation out of bounds: ratio={dt_ratio:.3}"
        );
        let metrics = aec.metrics();
        assert!(
            metrics.delay_ms >= 0,
            "AEC metrics should report non-negative delay"
        );
    }

    #[test]
    fn non_finite_capture_samples_are_sanitized() {
        let mut aec = AecProcessor::new();
        let render = [0.0_f32; AEC_FRAME_SAMPLES];
        let mut capture = [0.0_f32; AEC_FRAME_SAMPLES];
        capture[0] = f32::NAN;
        capture[1] = f32::INFINITY;
        capture[2] = f32::NEG_INFINITY;
        let mut output = [0.0_f32; AEC_FRAME_SAMPLES];
        aec.process_frame(&render, &capture, &mut output);
        assert!(
            output.iter().all(|s| s.is_finite()),
            "AEC output must remain finite on non-finite inputs"
        );
    }
}
