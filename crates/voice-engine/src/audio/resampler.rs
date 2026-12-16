//! Streaming sample-rate and channel converters built on `sonora-common-audio`.

use sonora_common_audio::push_sinc_resampler::PushSincResampler;
use voice_core::ports::PortError;

/// Target sample rate in hertz required by `sonora-aec3` and downstream VAD/ASR.
pub const CAPTURE_TARGET_SAMPLE_RATE_HZ: u32 = 16_000;

/// Default mono synthesis sample rate in hertz produced by Phase 1 TTS.
pub const DEFAULT_TTS_SAMPLE_RATE_HZ: u32 = 24_000;

/// Minimum `PushSincResampler` block length satisfying `block_size > KERNEL_SIZE (32)`.
const MIN_SINC_BLOCK_FRAMES: usize = 64;

/// Upper bound on derived resampler block length for non-10ms sample rates.
const MAX_SINC_BLOCK_FRAMES: usize = 19_200;

const fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let Some(rem) = a.checked_rem(b) else {
            break;
        };
        a = b;
        b = rem;
    }
    a
}

/// Computes `(source_frames, destination_frames)` block sizes for `PushSincResampler`.
///
/// Prefers exact 10 ms framing when both rates are divisible by 100 Hz and meet
/// `PushSincResampler`'s minimum kernel window size.
fn block_sizes_for_rates(
    input_rate_hz: u32,
    output_rate_hz: u32,
) -> Result<(usize, usize), PortError> {
    if input_rate_hz == 0 || output_rate_hz == 0 {
        return Err(PortError::Failed(format!(
            "sample rates must be positive (got {input_rate_hz} -> {output_rate_hz})"
        )));
    }

    if input_rate_hz.checked_rem(100) == Some(0) && output_rate_hz.checked_rem(100) == Some(0) {
        let src_10ms = usize::try_from(input_rate_hz.saturating_div(100))
            .map_err(|err| PortError::Failed(format!("input block size overflow: {err}")))?;
        let dst_10ms = usize::try_from(output_rate_hz.saturating_div(100))
            .map_err(|err| PortError::Failed(format!("output block size overflow: {err}")))?;
        if src_10ms >= MIN_SINC_BLOCK_FRAMES
            && dst_10ms >= MIN_SINC_BLOCK_FRAMES
            && src_10ms <= MAX_SINC_BLOCK_FRAMES
            && dst_10ms <= MAX_SINC_BLOCK_FRAMES
        {
            return Ok((src_10ms, dst_10ms));
        }
    }

    let divisor = gcd_u32(input_rate_hz, output_rate_hz).max(1);
    let base_src_u32 = input_rate_hz
        .checked_div(divisor)
        .ok_or_else(|| PortError::Failed("invalid sample rate divisor".to_owned()))?;
    let base_dst_u32 = output_rate_hz
        .checked_div(divisor)
        .ok_or_else(|| PortError::Failed("invalid sample rate divisor".to_owned()))?;
    let base_src = usize::try_from(base_src_u32)
        .map_err(|err| PortError::Failed(format!("reduced input rate overflow: {err}")))?;
    let base_dst = usize::try_from(base_dst_u32)
        .map_err(|err| PortError::Failed(format!("reduced output rate overflow: {err}")))?;

    let k_src = MIN_SINC_BLOCK_FRAMES.div_ceil(base_src);
    let k_dst = MIN_SINC_BLOCK_FRAMES.div_ceil(base_dst);
    let scale = k_src.max(k_dst).max(1);

    let src_block = base_src
        .checked_mul(scale)
        .filter(|&v| v <= MAX_SINC_BLOCK_FRAMES)
        .ok_or_else(|| {
            PortError::Failed(format!(
                "unsupported sample rate conversion ratio {input_rate_hz} -> {output_rate_hz}"
            ))
        })?;
    let dst_block = base_dst
        .checked_mul(scale)
        .filter(|&v| v <= MAX_SINC_BLOCK_FRAMES)
        .ok_or_else(|| {
            PortError::Failed(format!(
                "unsupported sample rate conversion ratio {input_rate_hz} -> {output_rate_hz}"
            ))
        })?;

    Ok((src_block, dst_block))
}

#[derive(Debug)]
enum MonoResamplerKind {
    Passthrough,
    Sinc {
        resampler: Box<PushSincResampler>,
        src_block: usize,
        dst_block: usize,
        pending_in: Vec<f32>,
        scratch_out: Vec<f32>,
    },
}

/// Streaming single-channel sample-rate converter backed by [`PushSincResampler`].
#[derive(Debug)]
pub struct MonoResampler {
    input_rate_hz: u32,
    output_rate_hz: u32,
    kind: MonoResamplerKind,
}

impl MonoResampler {
    /// Creates a mono resampler from `input_rate_hz` to `output_rate_hz`.
    ///
    /// When the two rates match, operates as a zero-delay passthrough.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if either rate is zero or the rate ratio exceeds
    /// supported block-size bounds.
    pub fn new(input_rate_hz: u32, output_rate_hz: u32) -> Result<Self, PortError> {
        if input_rate_hz == 0 || output_rate_hz == 0 {
            return Err(PortError::Failed(format!(
                "sample rates must be positive (got {input_rate_hz} -> {output_rate_hz})"
            )));
        }

        let kind = if input_rate_hz == output_rate_hz {
            MonoResamplerKind::Passthrough
        } else {
            let (src_block, dst_block) = block_sizes_for_rates(input_rate_hz, output_rate_hz)?;
            MonoResamplerKind::Sinc {
                resampler: Box::new(PushSincResampler::new(src_block, dst_block)),
                src_block,
                dst_block,
                pending_in: Vec::with_capacity(src_block.saturating_mul(2)),
                scratch_out: vec![0.0_f32; dst_block],
            }
        };

        Ok(Self {
            input_rate_hz,
            output_rate_hz,
            kind,
        })
    }

    /// Returns the expected input sample rate in hertz.
    #[must_use]
    pub const fn input_rate_hz(&self) -> u32 {
        self.input_rate_hz
    }

    /// Returns the produced output sample rate in hertz.
    #[must_use]
    pub const fn output_rate_hz(&self) -> u32 {
        self.output_rate_hz
    }

    /// Returns the number of input samples consumed per internal resampler block.
    #[must_use]
    pub const fn input_block_frames(&self) -> usize {
        match &self.kind {
            MonoResamplerKind::Passthrough => 1,
            MonoResamplerKind::Sinc { src_block, .. } => *src_block,
        }
    }

    /// Returns the number of output samples emitted per internal resampler block.
    #[must_use]
    pub const fn output_block_frames(&self) -> usize {
        match &self.kind {
            MonoResamplerKind::Passthrough => 1,
            MonoResamplerKind::Sinc { dst_block, .. } => *dst_block,
        }
    }

    /// Feeds mono `input` samples and appends resampled output samples to `output`.
    pub fn process(&mut self, input: &[f32], output: &mut Vec<f32>) {
        match &mut self.kind {
            MonoResamplerKind::Passthrough => {
                output.extend_from_slice(input);
            }
            MonoResamplerKind::Sinc {
                resampler,
                src_block,
                dst_block,
                pending_in,
                scratch_out,
            } => {
                pending_in.extend_from_slice(input);
                let mut consumed = 0_usize;
                for block in pending_in.chunks_exact(*src_block) {
                    let written = resampler.resample(block, scratch_out);
                    if let Some(valid) = scratch_out.get(..written.min(*dst_block)) {
                        output.extend_from_slice(valid);
                    }
                    consumed = consumed.saturating_add(*src_block);
                }
                if consumed > 0 {
                    drop(pending_in.drain(..consumed));
                }
            }
        }
    }

    /// Discards buffered partial input and resets internal sinc filter history.
    pub fn reset(&mut self) {
        if let MonoResamplerKind::Sinc {
            resampler,
            src_block,
            dst_block,
            pending_in,
            ..
        } = &mut self.kind
        {
            pending_in.clear();
            **resampler = PushSincResampler::new(*src_block, *dst_block);
        }
    }
}

/// Averages interleaved multi-channel PCM frames into mono samples appended to `out`.
///
/// # Errors
///
/// Returns [`PortError::Failed`] if `channels` is zero or `interleaved.len()` is not a
/// multiple of `channels`.
pub fn downmix_interleaved_to_mono(
    interleaved: &[f32],
    channels: u16,
    out: &mut Vec<f32>,
) -> Result<(), PortError> {
    if channels == 0 {
        return Err(PortError::Failed(
            "channel count must be at least 1".to_owned(),
        ));
    }
    let ch_count = usize::from(channels);
    if interleaved.len().checked_rem(ch_count) != Some(0) {
        return Err(PortError::Failed(format!(
            "interleaved capture length {} is not divisible by {channels} channels",
            interleaved.len()
        )));
    }
    if channels == 1 {
        out.extend_from_slice(interleaved);
        return Ok(());
    }

    let inv_channels = 1.0_f32 / f32::from(channels);
    out.reserve(interleaved.len().checked_div(ch_count).unwrap_or(0));
    for frame in interleaved.chunks_exact(ch_count) {
        let sum: f32 = frame.iter().copied().sum();
        out.push(sum * inv_channels);
    }
    Ok(())
}

/// Replicates each mono sample into `channels` interleaved output samples appended to `out`.
///
/// # Errors
///
/// Returns [`PortError::Failed`] if `channels` is zero.
pub fn upmix_mono_to_interleaved(
    mono: &[f32],
    channels: u16,
    out: &mut Vec<f32>,
) -> Result<(), PortError> {
    if channels == 0 {
        return Err(PortError::Failed(
            "channel count must be at least 1".to_owned(),
        ));
    }
    if channels == 1 {
        out.extend_from_slice(mono);
        return Ok(());
    }

    let ch_count = usize::from(channels);
    out.reserve(mono.len().saturating_mul(ch_count));
    for &sample in mono {
        for _ in 0..ch_count {
            out.push(sample);
        }
    }
    Ok(())
}

/// Normalizes interleaved device capture audio into mono target-rate PCM (typically 16 kHz).
#[derive(Debug)]
pub struct CaptureResampler {
    input_channels: u16,
    mono_resampler: MonoResampler,
    pending_interleaved: Vec<f32>,
    mono_scratch: Vec<f32>,
}

impl CaptureResampler {
    /// Creates a capture converter from `(input_rate_hz, input_channels)` to mono `target_rate_hz`.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if `input_channels` is zero or the rate conversion is invalid.
    pub fn new(
        input_rate_hz: u32,
        input_channels: u16,
        target_rate_hz: u32,
    ) -> Result<Self, PortError> {
        if input_channels == 0 {
            return Err(PortError::Failed(
                "capture channel count must be at least 1".to_owned(),
            ));
        }
        Ok(Self {
            input_channels,
            mono_resampler: MonoResampler::new(input_rate_hz, target_rate_hz)?,
            pending_interleaved: Vec::new(),
            mono_scratch: Vec::new(),
        })
    }

    /// Creates a capture converter targeting 16 kHz mono f32 PCM.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if `input_channels` is zero or `input_rate_hz` is invalid.
    pub fn to_16khz_mono(input_rate_hz: u32, input_channels: u16) -> Result<Self, PortError> {
        Self::new(input_rate_hz, input_channels, CAPTURE_TARGET_SAMPLE_RATE_HZ)
    }

    /// Returns the expected input device sample rate in hertz.
    #[must_use]
    pub const fn input_rate_hz(&self) -> u32 {
        self.mono_resampler.input_rate_hz()
    }

    /// Returns the configured input channel count.
    #[must_use]
    pub const fn input_channels(&self) -> u16 {
        self.input_channels
    }

    /// Returns the target output sample rate in hertz.
    #[must_use]
    pub const fn target_rate_hz(&self) -> u32 {
        self.mono_resampler.output_rate_hz()
    }

    /// Downmixes and resamples interleaved capture samples, appending mono output to `output`.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if internal downmix validation fails.
    pub fn process_interleaved(
        &mut self,
        interleaved: &[f32],
        output: &mut Vec<f32>,
    ) -> Result<(), PortError> {
        let ch_count = usize::from(self.input_channels);
        self.mono_scratch.clear();

        if self.pending_interleaved.is_empty() && interleaved.len().checked_rem(ch_count) == Some(0)
        {
            downmix_interleaved_to_mono(interleaved, self.input_channels, &mut self.mono_scratch)?;
        } else {
            self.pending_interleaved.extend_from_slice(interleaved);
            let complete_frames = self
                .pending_interleaved
                .len()
                .checked_div(ch_count)
                .unwrap_or(0);
            let complete_samples = complete_frames.saturating_mul(ch_count);
            if complete_samples > 0 {
                if let Some(slice) = self.pending_interleaved.get(..complete_samples) {
                    downmix_interleaved_to_mono(
                        slice,
                        self.input_channels,
                        &mut self.mono_scratch,
                    )?;
                }
                drop(self.pending_interleaved.drain(..complete_samples));
            }
        }

        if !self.mono_scratch.is_empty() {
            self.mono_resampler.process(&self.mono_scratch, output);
        }
        Ok(())
    }

    /// Clears buffered partial samples and resets the underlying sinc resampler.
    pub fn reset(&mut self) {
        self.pending_interleaved.clear();
        self.mono_scratch.clear();
        self.mono_resampler.reset();
    }
}

/// Converts mono TTS PCM chunks to the playback device's sample rate and interleaved channel count.
#[derive(Debug)]
pub struct PlaybackResampler {
    output_channels: u16,
    mono_resampler: MonoResampler,
    mono_scratch: Vec<f32>,
}

impl PlaybackResampler {
    /// Creates a playback converter from mono `input_rate_hz` to interleaved `(output_rate_hz, output_channels)`.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if `output_channels` is zero or the rate conversion is invalid.
    pub fn new(
        input_rate_hz: u32,
        output_rate_hz: u32,
        output_channels: u16,
    ) -> Result<Self, PortError> {
        if output_channels == 0 {
            return Err(PortError::Failed(
                "playback channel count must be at least 1".to_owned(),
            ));
        }
        Ok(Self {
            output_channels,
            mono_resampler: MonoResampler::new(input_rate_hz, output_rate_hz)?,
            mono_scratch: Vec::new(),
        })
    }

    /// Updates the expected mono input sample rate, reinitializing the resampler if it changed.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if `input_rate_hz` is zero or unsupported.
    pub fn set_input_rate_hz(&mut self, input_rate_hz: u32) -> Result<(), PortError> {
        if input_rate_hz == self.mono_resampler.input_rate_hz() {
            return Ok(());
        }
        let output_rate_hz = self.mono_resampler.output_rate_hz();
        self.mono_resampler = MonoResampler::new(input_rate_hz, output_rate_hz)?;
        Ok(())
    }

    /// Returns the expected mono input sample rate in hertz.
    #[must_use]
    pub const fn input_rate_hz(&self) -> u32 {
        self.mono_resampler.input_rate_hz()
    }

    /// Returns the target output device sample rate in hertz.
    #[must_use]
    pub const fn output_rate_hz(&self) -> u32 {
        self.mono_resampler.output_rate_hz()
    }

    /// Returns the configured output channel count.
    #[must_use]
    pub const fn output_channels(&self) -> u16 {
        self.output_channels
    }

    /// Resamples mono input and appends interleaved output frames to `interleaved_out`.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if upmixing fails.
    pub fn process_mono_to_interleaved(
        &mut self,
        mono_input: &[f32],
        interleaved_out: &mut Vec<f32>,
    ) -> Result<(), PortError> {
        self.mono_scratch.clear();
        self.mono_resampler
            .process(mono_input, &mut self.mono_scratch);
        if !self.mono_scratch.is_empty() {
            upmix_mono_to_interleaved(&self.mono_scratch, self.output_channels, interleaved_out)?;
        }
        Ok(())
    }

    /// Clears buffered partial samples and resets the underlying sinc resampler.
    pub fn reset(&mut self) {
        self.mono_scratch.clear();
        self.mono_resampler.reset();
    }
}

#[cfg(test)]
mod tests {
    use core::f32::consts::TAU;

    use super::*;

    fn sine_wave(sample_rate_hz: u32, freq_hz: u32, frames: usize, amplitude: f32) -> Vec<f32> {
        let rate_f32 = f32::from(u16::try_from(sample_rate_hz).expect("sample rate fits u16"));
        let freq_f32 = f32::from(u16::try_from(freq_hz).expect("freq fits u16"));
        (0..frames)
            .map(|idx| {
                let idx_u32 = u32::try_from(idx).expect("frame index fits u32");
                let wrapped = u16::try_from(idx_u32.checked_rem(sample_rate_hz).unwrap_or(0))
                    .expect("wrapped index fits u16");
                let phase = TAU * freq_f32 * f32::from(wrapped) / rate_f32;
                amplitude * phase.sin()
            })
            .collect()
    }

    fn rms(samples: &[f32]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum_sq: f64 = samples
            .iter()
            .map(|&s| {
                let v = f64::from(s);
                v * v
            })
            .sum();
        let len = f64::from(u32::try_from(samples.len()).expect("len fits u32"));
        (sum_sq / len).sqrt()
    }

    fn tone_magnitude(samples: &[f32], sample_rate_hz: u32, freq_hz: u32) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let rate_f64 = f64::from(sample_rate_hz);
        let freq_f64 = f64::from(freq_hz);
        let mut re = 0.0_f64;
        let mut im = 0.0_f64;
        for (idx, &sample) in samples.iter().enumerate() {
            let idx_f64 = f64::from(u32::try_from(idx).expect("index fits u32"));
            let angle = core::f64::consts::TAU * freq_f64 * idx_f64 / rate_f64;
            let s = f64::from(sample);
            re += s * angle.cos();
            im += s * angle.sin();
        }
        let len = f64::from(u32::try_from(samples.len()).expect("len fits u32"));
        (re * re + im * im).sqrt() * 2.0 / len
    }

    #[test]
    fn rejects_invalid_rates_and_channels() {
        assert!(
            matches!(MonoResampler::new(0, 16_000), Err(PortError::Failed(_))),
            "zero input rate must fail"
        );
        assert!(
            matches!(MonoResampler::new(16_000, 0), Err(PortError::Failed(_))),
            "zero output rate must fail"
        );
        assert!(
            matches!(
                CaptureResampler::to_16khz_mono(48_000, 0),
                Err(PortError::Failed(_))
            ),
            "zero capture channels must fail"
        );
        assert!(
            matches!(
                PlaybackResampler::new(24_000, 48_000, 0),
                Err(PortError::Failed(_))
            ),
            "zero playback channels must fail"
        );
        let mut out = Vec::new();
        assert!(
            matches!(
                downmix_interleaved_to_mono(&[0.1, 0.2, 0.3], 2, &mut out),
                Err(PortError::Failed(_))
            ),
            "non-multiple interleaved length must fail"
        );
    }

    #[test]
    fn downmix_and_upmix_preserve_exact_channel_math() {
        let mut mono = Vec::new();
        downmix_interleaved_to_mono(&[0.5, -0.5, 0.8, 0.2], 2, &mut mono)
            .expect("stereo downmix succeeds");
        assert_eq!(mono.len(), 2, "stereo downmix emits 2 mono frames");
        assert!(mono[0].abs() < 1e-6, "average of +0.5 and -0.5 is 0.0");
        assert!(
            (mono[1] - 0.5).abs() < 1e-6,
            "average of 0.8 and 0.2 is 0.5"
        );

        let mut interleaved = Vec::new();
        upmix_mono_to_interleaved(&[0.25, -0.75], 4, &mut interleaved).expect("4ch upmix succeeds");
        assert_eq!(
            interleaved,
            vec![0.25, 0.25, 0.25, 0.25, -0.75, -0.75, -0.75, -0.75],
            "4ch upmix duplicates each mono sample four times"
        );
    }

    #[test]
    fn capture_resampler_converts_all_rates_to_16khz_mono() {
        for &rate_hz in &[16_000_u32, 24_000, 44_100, 48_000] {
            for &channels in &[1_u16, 2] {
                let mut resampler = CaptureResampler::to_16khz_mono(rate_hz, channels)
                    .expect("capture resampler constructs");
                assert_eq!(
                    resampler.target_rate_hz(),
                    16_000,
                    "target rate must be 16 kHz"
                );
                assert_eq!(resampler.input_rate_hz(), rate_hz, "input rate matches");
                assert_eq!(resampler.input_channels(), channels, "input channels match");

                // 500 ms of 440 Hz tone.
                let frames = usize::try_from(rate_hz / 2).expect("frames fit usize");
                let mono = sine_wave(rate_hz, 440, frames, 0.5);
                let mut interleaved = Vec::new();
                upmix_mono_to_interleaved(&mono, channels, &mut interleaved)
                    .expect("upmix succeeds");

                let mut out = Vec::new();
                // Feed in irregular chunks (including odd sample counts) to verify framing safety.
                for chunk in interleaved.chunks(97) {
                    resampler
                        .process_interleaved(chunk, &mut out)
                        .expect("chunk processing succeeds");
                }

                // Exact 500 ms at 16 kHz = 8000 samples (minus at most one block tail < 10 ms).
                assert!(
                    out.len() >= 7_840 && out.len() <= 8_000,
                    "unexpected output length {} for {rate_hz} Hz {channels}ch",
                    out.len()
                );

                let settled = &out[1_600..];
                let out_rms = rms(settled);
                let expected_rms = 0.5 / core::f64::consts::SQRT_2;
                assert!(
                    (out_rms - expected_rms).abs() < 0.03,
                    "RMS mismatch at {rate_hz} Hz {channels}ch: got {out_rms}, expected ~{expected_rms}"
                );

                let mag_440 = tone_magnitude(settled, 16_000, 440);
                let mag_1000 = tone_magnitude(settled, 16_000, 1_000);
                assert!(
                    mag_440 > 0.45 && mag_1000 < 0.02,
                    "tone fidelity failed at {rate_hz} Hz {channels}ch: 440Hz={mag_440}, 1000Hz={mag_1000}"
                );
            }
        }
    }

    #[test]
    fn playback_resampler_converts_24khz_mono_across_output_rates_and_channels() {
        let input_frames = 12_000_usize; // 500 ms at 24 kHz
        let mono = sine_wave(24_000, 440, input_frames, 0.4);

        for &out_rate_hz in &[16_000_u32, 24_000, 44_100, 48_000] {
            for &out_channels in &[1_u16, 2] {
                let mut resampler = PlaybackResampler::new(24_000, out_rate_hz, out_channels)
                    .expect("playback resampler constructs");
                assert_eq!(resampler.input_rate_hz(), 24_000, "input rate is 24 kHz");
                assert_eq!(
                    resampler.output_rate_hz(),
                    out_rate_hz,
                    "output rate matches"
                );
                assert_eq!(
                    resampler.output_channels(),
                    out_channels,
                    "output channels match"
                );

                let mut interleaved_out = Vec::new();
                for chunk in mono.chunks(240) {
                    resampler
                        .process_mono_to_interleaved(chunk, &mut interleaved_out)
                        .expect("playback resample succeeds");
                }

                let ch_usize = usize::from(out_channels);
                assert_eq!(
                    interleaved_out.len() % ch_usize,
                    0,
                    "output length must be frame-aligned"
                );

                let emitted_frames = interleaved_out.len() / ch_usize;
                let expected_frames = usize::try_from(out_rate_hz / 2).expect("frames fit usize");
                assert_eq!(
                    emitted_frames, expected_frames,
                    "exact frame count expected at {out_rate_hz} Hz"
                );

                let mut left_channel = Vec::with_capacity(emitted_frames);
                for frame in interleaved_out.chunks_exact(ch_usize) {
                    left_channel.push(frame[0]);
                    if out_channels == 2 {
                        assert!(
                            (frame[0] - frame[1]).abs() < f32::EPSILON,
                            "stereo upmix must match across channels"
                        );
                    }
                }

                let skip = usize::try_from(out_rate_hz / 10).expect("100 ms fits usize");
                let settled = &left_channel[skip..];
                let out_rms = rms(settled);
                let expected_rms = 0.4 / core::f64::consts::SQRT_2;
                assert!(
                    (out_rms - expected_rms).abs() < 0.03,
                    "playback RMS mismatch at {out_rate_hz} Hz: got {out_rms}, expected ~{expected_rms}"
                );

                let mag_440 = tone_magnitude(settled, out_rate_hz, 440);
                assert!(
                    mag_440 > 0.35,
                    "playback 440 Hz magnitude too low at {out_rate_hz} Hz: {mag_440}"
                );
            }
        }
    }

    #[test]
    fn resampler_reset_clears_buffered_state_and_rate_change_works() {
        let mut resampler =
            PlaybackResampler::new(24_000, 48_000, 1).expect("playback resampler constructs");
        let mut out = Vec::new();
        // Feed 100 samples (< 240 block) so it remains buffered inside MonoResampler.
        resampler
            .process_mono_to_interleaved(&[0.5; 100], &mut out)
            .expect("partial chunk accepted");
        assert!(out.is_empty(), "partial block should remain buffered");

        resampler.reset();
        // After reset, feeding 240 zeros must produce 480 clean samples starting from zero state.
        resampler
            .process_mono_to_interleaved(&[0.0; 240], &mut out)
            .expect("post-reset zero block succeeds");
        assert_eq!(out.len(), 480, "one 10 ms block emitted after reset");
        assert!(
            out.iter().all(|&s| s.abs() < 1e-6),
            "reset must discard pre-reset buffered non-zero samples"
        );

        resampler
            .set_input_rate_hz(16_000)
            .expect("switching input rate succeeds");
        assert_eq!(resampler.input_rate_hz(), 16_000, "rate updated");
        // Verify non-100Hz-aligned rate fallback also constructs cleanly.
        let custom = MonoResampler::new(11_025, 16_000).expect("custom rational rate succeeds");
        assert!(
            custom.input_block_frames() >= MIN_SINC_BLOCK_FRAMES
                && custom.output_block_frames() >= MIN_SINC_BLOCK_FRAMES,
            "custom block sizes satisfy kernel floor"
        );
    }
}
