//! Hardware-independent ring-buffered full-duplex audio pipeline implementing `DuplexAudio`.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rtrb::{Consumer, Producer, RingBuffer};
use voice_core::TurnId;
use voice_core::ports::{AudioChunk, DuplexAudio, PortError};

use super::DuplexAudioConfig;
use super::aec::{AEC_FRAME_SAMPLES, AEC_SAMPLE_RATE_HZ, AecProcessor};
use super::playback::{PlaybackRenderer, PlaybackShared, PlaybackWriter, playback_channel};
use super::resampler::{CaptureResampler, MonoResampler, PlaybackResampler};

/// Maximum lead in 16 kHz samples allowed in the render-reference queue ahead of capture.
const MAX_REF_LEAD_SAMPLES: usize = AEC_FRAME_SAMPLES * 25;

/// Hardware stream sample rates and channel counts bridging callbacks to [`DuplexPipeline`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DuplexStreamFormat {
    /// Capture stream sample rate in hertz.
    pub capture_sample_rate_hz: u32,
    /// Capture stream channel count.
    pub capture_channels: u16,
    /// Output (playback) stream sample rate in hertz.
    pub playback_sample_rate_hz: u32,
    /// Output (playback) stream channel count.
    pub playback_channels: u16,
}

/// Lock-free, allocation-free capture ring producer owned by the audio input callback.
#[derive(Debug)]
pub struct CaptureWriter {
    capture_tx: Producer<f32>,
    channels: u16,
    dropped_frames: Arc<AtomicU64>,
}

impl CaptureWriter {
    pub(super) const fn new(
        capture_tx: Producer<f32>,
        channels: u16,
        dropped_frames: Arc<AtomicU64>,
    ) -> Self {
        Self {
            capture_tx,
            channels,
            dropped_frames,
        }
    }

    /// Pushes interleaved capture samples converted to `f32` without blocking or allocating.
    ///
    /// Whole frames are dropped (and counted) if the capture ring buffer is full so frame
    /// alignment is always preserved.
    pub fn push_samples<S, F>(&mut self, samples: &[S], mut convert: F)
    where
        S: Copy,
        F: FnMut(S) -> f32,
    {
        let ch_count = usize::from(self.channels);
        if ch_count == 0 {
            return;
        }
        for frame in samples.chunks_exact(ch_count) {
            if self.capture_tx.slots() < ch_count {
                let _: u64 = self.dropped_frames.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            for &raw in frame {
                if self.capture_tx.push(convert(raw)).is_err() {
                    let _: u64 = self.dropped_frames.fetch_add(1, Ordering::Relaxed);
                    break;
                }
            }
        }
    }

    /// Pushes interleaved `f32` capture samples without blocking or allocating.
    pub fn push_f32(&mut self, samples: &[f32]) {
        self.push_samples(samples, |sample| sample);
    }

    /// Returns the total number of capture frames dropped due to ring overflow.
    #[must_use]
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }
}

/// Output of [`DuplexPipeline::create`] splitting engine control from callback endpoints.
#[derive(Debug)]
pub struct DuplexPipelineParts {
    /// Engine-side [`DuplexAudio`] implementation.
    pub pipeline: DuplexPipeline,
    /// Input-callback-side lock-free capture producer.
    pub capture_writer: CaptureWriter,
    /// Output-callback-side lock-free playback renderer and reference mirror.
    pub playback_renderer: PlaybackRenderer,
}

fn ring_capacity_frames(sample_rate_hz: u32, duration_ms: u32) -> Result<usize, PortError> {
    let frames = u64::from(sample_rate_hz)
        .saturating_mul(u64::from(duration_ms))
        .saturating_div(1_000)
        .max(u64::from(sample_rate_hz).saturating_div(50).max(32));
    usize::try_from(frames)
        .map_err(|err| PortError::Failed(format!("ring buffer capacity overflow: {err}")))
}

/// Lock-free capture and flush half produced by [`DuplexPipeline::split`].
#[derive(Debug)]
pub struct DuplexCapture {
    capture_rx: Consumer<f32>,
    ref_rx: Consumer<f32>,
    playback_shared: Arc<PlaybackShared>,
    capture_dropped_frames: Arc<AtomicU64>,
    capture_resampler: CaptureResampler,
    ref_resampler: MonoResampler,
    aec: AecProcessor,
    capture_16k: VecDeque<f32>,
    ref_16k: VecDeque<f32>,
    raw_capture_scratch: Vec<f32>,
    raw_ref_scratch: Vec<f32>,
    resampled_scratch: Vec<f32>,
    capture_channels: u16,
}

impl DuplexCapture {
    /// Returns the echo-cancelled capture stream sample rate in hertz (`16_000` Hz).
    #[must_use]
    pub const fn capture_sample_rate_hz(&self) -> u32 {
        AEC_SAMPLE_RATE_HZ
    }

    /// Pops the next available echo-cancelled 16 kHz mono capture chunk, or `None` if unavailable.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Unavailable`] if the capture producer closed and all buffered samples
    /// have been read, or [`PortError::Failed`] on capture resampling errors.
    pub fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError> {
        self.drain_capture_ring()?;
        self.drain_reference_ring();

        if self.capture_16k.len() < AEC_FRAME_SAMPLES {
            if self.capture_rx.is_abandoned() && self.capture_rx.is_empty() {
                return Err(PortError::Unavailable(
                    "capture audio producer closed".to_owned(),
                ));
            }
            return Ok(None);
        }

        let frames_ready = self.capture_16k.len().saturating_div(AEC_FRAME_SAMPLES);
        let mut out_pcm = Vec::with_capacity(frames_ready.saturating_mul(AEC_FRAME_SAMPLES));
        let mut cap_frame = [0.0_f32; AEC_FRAME_SAMPLES];
        let mut ref_frame = [0.0_f32; AEC_FRAME_SAMPLES];
        let mut aec_out = [0.0_f32; AEC_FRAME_SAMPLES];

        while self.capture_16k.len() >= AEC_FRAME_SAMPLES {
            for slot in &mut cap_frame {
                *slot = self.capture_16k.pop_front().unwrap_or(0.0_f32);
            }
            for slot in &mut ref_frame {
                *slot = self.ref_16k.pop_front().unwrap_or(0.0_f32);
            }
            self.aec.process_frame(&ref_frame, &cap_frame, &mut aec_out);
            out_pcm.extend_from_slice(&aec_out);
        }

        Ok(Some(AudioChunk {
            pcm: out_pcm,
            sample_rate_hz: AEC_SAMPLE_RATE_HZ,
        }))
    }

    /// Lock-free fence and epoch bump immediately flushing any queued playback for `turn_id`.
    ///
    /// # Errors
    ///
    /// Propagates epoch overflow from [`PlaybackShared::flush_turn`].
    pub fn flush_playback(&self, turn_id: TurnId) -> Result<(), PortError> {
        let _: u64 = self.playback_shared.flush_turn(turn_id)?;
        Ok(())
    }

    /// Sets whether active playback should smoothly duck toward [`crate::audio::DEFAULT_DUCK_GAIN`].
    pub fn set_playback_ducked(&self, ducked: bool) {
        self.playback_shared.set_playback_ducked(ducked);
    }

    /// Returns `true` when playback ducking is currently requested.
    #[must_use]
    pub fn is_playback_ducked(&self) -> bool {
        self.playback_shared.is_playback_ducked()
    }

    /// Returns a shared handle to lock-free playback DAC and drain counters.
    #[must_use]
    pub fn playback_shared(&self) -> Arc<PlaybackShared> {
        Arc::clone(&self.playback_shared)
    }

    /// Returns the most recent non-zero [`TurnId`] rendered at the DAC, if any.
    #[must_use]
    pub fn last_rendered_turn_id(&self) -> Option<TurnId> {
        self.playback_shared.last_rendered_turn_id()
    }

    /// Returns the cumulative number of interleaved samples pushed into the speaker ring.
    #[must_use]
    pub fn enqueued_samples(&self) -> u64 {
        self.playback_shared.enqueued_samples()
    }

    /// Returns the cumulative number of interleaved samples popped or drained from the speaker ring.
    #[must_use]
    pub fn consumed_samples(&self) -> u64 {
        self.playback_shared.consumed_samples()
    }

    /// Returns the current monotonic playback epoch.
    #[must_use]
    pub fn playback_epoch(&self) -> u64 {
        self.playback_shared.playback_epoch()
    }

    /// Returns the number of input capture frames dropped due to capture ring overflow.
    #[must_use]
    pub fn capture_dropped_frames(&self) -> u64 {
        self.capture_dropped_frames.load(Ordering::Relaxed)
    }

    /// Returns the number of render-reference frames dropped due to reference ring overflow.
    #[must_use]
    pub fn reference_dropped_frames(&self) -> u64 {
        self.playback_shared.ref_dropped_frames()
    }

    fn drain_capture_ring(&mut self) -> Result<(), PortError> {
        let ch_count = usize::from(self.capture_channels);
        let available_samples = self.capture_rx.slots();
        let complete_frames = available_samples.checked_div(ch_count).unwrap_or(0);
        let sample_count = complete_frames.saturating_mul(ch_count);
        if sample_count == 0 {
            return Ok(());
        }

        self.raw_capture_scratch.clear();
        for _ in 0..sample_count {
            match self.capture_rx.pop() {
                Ok(sample) => self.raw_capture_scratch.push(sample),
                Err(_) => break,
            }
        }

        self.resampled_scratch.clear();
        self.capture_resampler
            .process_interleaved(&self.raw_capture_scratch, &mut self.resampled_scratch)?;
        self.capture_16k.extend(self.resampled_scratch.drain(..));
        Ok(())
    }

    fn drain_reference_ring(&mut self) {
        let available = self.ref_rx.slots();
        if available > 0 {
            self.raw_ref_scratch.clear();
            for _ in 0..available {
                match self.ref_rx.pop() {
                    Ok(sample) => self.raw_ref_scratch.push(sample),
                    Err(_) => break,
                }
            }
            self.resampled_scratch.clear();
            self.ref_resampler
                .process(&self.raw_ref_scratch, &mut self.resampled_scratch);
            self.ref_16k.extend(self.resampled_scratch.drain(..));
        }

        let max_ref_backlog = self.capture_16k.len().saturating_add(MAX_REF_LEAD_SAMPLES);
        if self.ref_16k.len() > max_ref_backlog {
            let excess = self.ref_16k.len().saturating_sub(max_ref_backlog);
            drop(self.ref_16k.drain(..excess));
        }
    }
}

/// Playback feeder half produced by [`DuplexPipeline::split`].
#[derive(Debug)]
pub struct DuplexPlayback {
    playback_writer: PlaybackWriter,
    playback_shared: Arc<PlaybackShared>,
    playback_resampler: PlaybackResampler,
    playback_scratch: Vec<f32>,
    output_sample_rate_hz: u32,
    observed_epoch: u64,
}

impl DuplexPlayback {
    /// Returns the playback stream sample rate in hertz.
    #[must_use]
    pub const fn playback_sample_rate_hz(&self) -> u32 {
        self.output_sample_rate_hz
    }

    /// Returns the number of interleaved output channels.
    #[must_use]
    pub const fn playback_channels(&self) -> u16 {
        self.playback_writer.channels()
    }

    /// Resets the playback resampler whenever another thread bumped the playback epoch.
    fn sync_epoch_and_reset_resampler(&mut self) {
        let current_epoch = self.playback_shared.playback_epoch();
        if current_epoch != self.observed_epoch {
            self.playback_resampler.reset();
            self.observed_epoch = current_epoch;
        }
    }

    /// Queues a synthesized playback audio chunk for `turn_id` without blocking.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Cancelled`] if `turn_id` was flushed, [`PortError::Unavailable`] if
    /// the output consumer closed, or [`PortError::Failed`] if resampling fails or the ring is full.
    pub fn write_playback(&mut self, turn_id: TurnId, chunk: &AudioChunk) -> Result<(), PortError> {
        self.sync_epoch_and_reset_resampler();
        if self.playback_writer.is_turn_cancelled(turn_id) {
            return Err(PortError::Cancelled);
        }
        if chunk.sample_rate_hz == 0 {
            return Err(PortError::Failed(
                "playback chunk sample_rate_hz must be positive".to_owned(),
            ));
        }
        if chunk.pcm.is_empty() {
            return self
                .playback_writer
                .write_interleaved_nonblocking(turn_id, &[]);
        }

        self.playback_resampler
            .set_input_rate_hz(chunk.sample_rate_hz)?;
        self.playback_scratch.clear();
        self.playback_resampler
            .process_mono_to_interleaved(&chunk.pcm, &mut self.playback_scratch)?;

        let result = self
            .playback_writer
            .write_interleaved_nonblocking(turn_id, &self.playback_scratch);
        if matches!(result, Err(PortError::Cancelled)) {
            self.sync_epoch_and_reset_resampler();
        }
        result
    }

    /// Queues playback audio for `turn_id`, waiting up to `max_wait` for ring space while
    /// aborting immediately on barge-in cancellation.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Cancelled`] on barge-in, [`PortError::Unavailable`] if the output
    /// consumer closed, or [`PortError::Failed`] on invalid chunk sample rate or write timeout.
    pub fn write_playback_with_backpressure(
        &mut self,
        turn_id: TurnId,
        chunk: &AudioChunk,
        max_wait: Duration,
    ) -> Result<(), PortError> {
        self.sync_epoch_and_reset_resampler();
        if self.playback_writer.is_turn_cancelled(turn_id) {
            return Err(PortError::Cancelled);
        }
        if chunk.sample_rate_hz == 0 {
            return Err(PortError::Failed(
                "playback chunk sample_rate_hz must be positive".to_owned(),
            ));
        }
        if chunk.pcm.is_empty() {
            return self
                .playback_writer
                .write_interleaved_nonblocking(turn_id, &[]);
        }

        self.playback_resampler
            .set_input_rate_hz(chunk.sample_rate_hz)?;
        self.playback_scratch.clear();
        self.playback_resampler
            .process_mono_to_interleaved(&chunk.pcm, &mut self.playback_scratch)?;

        let result = self.playback_writer.write_interleaved_with_backpressure(
            turn_id,
            &self.playback_scratch,
            max_wait,
        );
        if matches!(result, Err(PortError::Cancelled)) {
            self.sync_epoch_and_reset_resampler();
        }
        result
    }

    /// Fences `turn_id`, bumps the playback epoch, and resets the playback resampler.
    ///
    /// # Errors
    ///
    /// Propagates epoch overflow from [`PlaybackWriter::flush_playback`].
    pub fn flush_playback(&mut self, turn_id: TurnId) -> Result<(), PortError> {
        self.playback_resampler.reset();
        let new_epoch = self.playback_writer.flush_playback(turn_id)?;
        self.observed_epoch = new_epoch;
        Ok(())
    }

    /// Returns a shared handle to lock-free playback DAC and drain counters.
    #[must_use]
    pub fn playback_shared(&self) -> Arc<PlaybackShared> {
        Arc::clone(&self.playback_shared)
    }

    /// Returns the most recent non-zero [`TurnId`] rendered at the DAC, if any.
    #[must_use]
    pub fn last_rendered_turn_id(&self) -> Option<TurnId> {
        self.playback_shared.last_rendered_turn_id()
    }

    /// Returns the cumulative number of interleaved samples pushed into the speaker ring.
    #[must_use]
    pub fn enqueued_samples(&self) -> u64 {
        self.playback_shared.enqueued_samples()
    }

    /// Returns the cumulative number of interleaved samples popped or drained from the speaker ring.
    #[must_use]
    pub fn consumed_samples(&self) -> u64 {
        self.playback_shared.consumed_samples()
    }

    /// Returns the current monotonic playback epoch.
    #[must_use]
    pub fn playback_epoch(&self) -> u64 {
        self.playback_shared.playback_epoch()
    }

    /// Returns `true` if `turn_id` has been fenced by an earlier or equal flush.
    #[must_use]
    pub fn is_turn_cancelled(&self, turn_id: TurnId) -> bool {
        self.playback_writer.is_turn_cancelled(turn_id)
    }
}

/// Hardware-independent full-duplex audio pipeline combining `rtrb` rings, resamplers, and `sonora-aec3`.
#[derive(Debug)]
pub struct DuplexPipeline {
    capture: DuplexCapture,
    playback: DuplexPlayback,
}

impl DuplexPipeline {
    /// Constructs a full-duplex audio pipeline and its lock-free callback endpoints.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if `config` or `format` contains invalid rates, zero channel
    /// counts, or overflowing ring capacities.
    pub fn create(
        format: DuplexStreamFormat,
        config: DuplexAudioConfig,
    ) -> Result<DuplexPipelineParts, PortError> {
        config.validate()?;
        if format.capture_channels == 0 || format.playback_channels == 0 {
            return Err(PortError::Failed(
                "stream channel counts must be at least 1".to_owned(),
            ));
        }

        let capture_resampler = CaptureResampler::to_16khz_mono(
            format.capture_sample_rate_hz,
            format.capture_channels,
        )?;
        let ref_resampler = MonoResampler::new(format.playback_sample_rate_hz, AEC_SAMPLE_RATE_HZ)?;
        let playback_resampler = PlaybackResampler::new(
            config.default_tts_sample_rate_hz,
            format.playback_sample_rate_hz,
            format.playback_channels,
        )?;

        let capture_frames =
            ring_capacity_frames(format.capture_sample_rate_hz, config.capture_ring_ms)?;
        let capture_samples = capture_frames
            .checked_mul(usize::from(format.capture_channels))
            .ok_or_else(|| PortError::Failed("capture ring sample capacity overflow".to_owned()))?;
        let (capture_tx, capture_rx) = RingBuffer::new(capture_samples);
        let capture_dropped_frames = Arc::new(AtomicU64::new(0));

        let playback_frames =
            ring_capacity_frames(format.playback_sample_rate_hz, config.playback_ring_ms)?;
        let ref_frames =
            ring_capacity_frames(format.playback_sample_rate_hz, config.reference_ring_ms)?;

        let (playback_writer, playback_renderer, ref_rx, playback_shared) = playback_channel(
            format.playback_sample_rate_hz,
            format.playback_channels,
            playback_frames,
            ref_frames,
            config.barge_in_fade_ms,
            config.yield_fade_ms,
        )?;

        let capture_writer = CaptureWriter::new(
            capture_tx,
            format.capture_channels,
            Arc::clone(&capture_dropped_frames),
        );

        let initial_epoch = playback_shared.playback_epoch();
        let capture = DuplexCapture {
            capture_rx,
            ref_rx,
            playback_shared: Arc::clone(&playback_shared),
            capture_dropped_frames,
            capture_resampler,
            ref_resampler,
            aec: AecProcessor::new(),
            capture_16k: VecDeque::with_capacity(AEC_FRAME_SAMPLES.saturating_mul(16)),
            ref_16k: VecDeque::with_capacity(AEC_FRAME_SAMPLES.saturating_mul(16)),
            raw_capture_scratch: Vec::with_capacity(capture_samples),
            raw_ref_scratch: Vec::with_capacity(ref_frames),
            resampled_scratch: Vec::with_capacity(AEC_FRAME_SAMPLES.saturating_mul(8)),
            capture_channels: format.capture_channels,
        };
        let playback = DuplexPlayback {
            playback_writer,
            playback_shared,
            playback_resampler,
            playback_scratch: Vec::with_capacity(playback_frames),
            output_sample_rate_hz: format.playback_sample_rate_hz,
            observed_epoch: initial_epoch,
        };
        let pipeline = Self { capture, playback };

        Ok(DuplexPipelineParts {
            pipeline,
            capture_writer,
            playback_renderer,
        })
    }

    /// Splits this pipeline into independent lock-free [`DuplexCapture`] and [`DuplexPlayback`] halves.
    #[must_use]
    pub fn split(self) -> (DuplexCapture, DuplexPlayback) {
        (self.capture, self.playback)
    }

    /// Queues playback audio for `turn_id`, waiting up to `max_wait` for ring space while
    /// aborting immediately on barge-in cancellation.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Cancelled`] on barge-in, [`PortError::Unavailable`] if the output
    /// consumer closed, or [`PortError::Failed`] on invalid chunk sample rate or write timeout.
    pub fn write_playback_with_backpressure(
        &mut self,
        turn_id: TurnId,
        chunk: &AudioChunk,
        max_wait: Duration,
    ) -> Result<(), PortError> {
        self.playback
            .write_playback_with_backpressure(turn_id, chunk, max_wait)
    }

    /// Returns the number of input capture frames dropped due to capture ring overflow.
    #[must_use]
    pub fn capture_dropped_frames(&self) -> u64 {
        self.capture.capture_dropped_frames()
    }

    /// Returns the number of render-reference frames dropped due to reference ring overflow.
    #[must_use]
    pub fn reference_dropped_frames(&self) -> u64 {
        self.capture.reference_dropped_frames()
    }

    /// Returns the current monotonic playback epoch.
    #[must_use]
    pub fn playback_epoch(&self) -> u64 {
        self.playback.playback_epoch()
    }

    /// Returns the most recent non-zero [`TurnId`] rendered at the DAC, if any.
    #[must_use]
    pub fn last_rendered_turn_id(&self) -> Option<TurnId> {
        self.playback.last_rendered_turn_id()
    }

    /// Returns the cumulative number of interleaved samples pushed into the speaker ring.
    #[must_use]
    pub fn enqueued_samples(&self) -> u64 {
        self.playback.enqueued_samples()
    }

    /// Returns the cumulative number of interleaved samples popped or drained from the speaker ring.
    #[must_use]
    pub fn consumed_samples(&self) -> u64 {
        self.playback.consumed_samples()
    }
}

impl DuplexAudio for DuplexPipeline {
    fn capture_sample_rate_hz(&self) -> u32 {
        self.capture.capture_sample_rate_hz()
    }

    fn playback_sample_rate_hz(&self) -> u32 {
        self.playback.playback_sample_rate_hz()
    }

    fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError> {
        self.capture.read_capture()
    }

    fn write_playback(&mut self, turn_id: TurnId, chunk: &AudioChunk) -> Result<(), PortError> {
        self.playback.write_playback(turn_id, chunk)
    }

    fn flush_playback(&mut self, turn_id: TurnId) -> Result<(), PortError> {
        self.playback.flush_playback(turn_id)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::audio::{DEFAULT_DUCK_GAIN, DEFAULT_FADE_MS, DEFAULT_YIELD_FADE_MS};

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
    fn duplex_pipeline_works_through_trait_object_and_reports_rates() {
        let format = DuplexStreamFormat {
            capture_sample_rate_hz: 48_000,
            capture_channels: 2,
            playback_sample_rate_hz: 44_100,
            playback_channels: 2,
        };
        let parts = DuplexPipeline::create(
            format,
            DuplexAudioConfig {
                yield_fade_ms: 0,
                ..DuplexAudioConfig::default()
            },
        )
        .expect("pipeline constructs");
        let mut pipeline = parts.pipeline;
        let mut capture_writer = parts.capture_writer;
        let mut playback_renderer = parts.playback_renderer;

        let audio: &mut dyn DuplexAudio = &mut pipeline;
        assert_eq!(
            audio.capture_sample_rate_hz(),
            16_000,
            "capture rate is normalized 16 kHz"
        );
        assert_eq!(
            audio.playback_sample_rate_hz(),
            44_100,
            "playback rate matches output device"
        );
        assert_eq!(
            audio.read_capture().expect("empty read succeeds"),
            None,
            "no capture chunk ready before 10 ms arrives"
        );

        // Push 5 ms (< 10 ms): still None.
        capture_writer.push_f32(&[0.0_f32; 480]);
        assert_eq!(
            audio.read_capture().expect("partial read succeeds"),
            None,
            "less than 10 ms remains buffered"
        );

        // Push another 5 ms -> completes 10 ms (480 stereo frames = 960 samples).
        capture_writer.push_f32(&[0.0_f32; 480]);
        let mut spk = vec![0.0_f32; 882];
        playback_renderer.render_interleaved(&mut spk);

        let chunk = audio
            .read_capture()
            .expect("10 ms read succeeds")
            .expect("10 ms chunk emitted");
        assert_eq!(chunk.sample_rate_hz, 16_000, "chunk rate is 16 kHz");
        assert_eq!(chunk.pcm.len(), 160, "one 10 ms 16 kHz frame emitted");
    }

    #[test]
    fn pipeline_cancels_echo_across_mismatched_rates_and_preserves_near_end() {
        let format = DuplexStreamFormat {
            capture_sample_rate_hz: 48_000,
            capture_channels: 2,
            playback_sample_rate_hz: 44_100,
            playback_channels: 2,
        };
        let parts = DuplexPipeline::create(
            format,
            DuplexAudioConfig {
                yield_fade_ms: 0,
                ..DuplexAudioConfig::default()
            },
        )
        .expect("pipeline constructs");
        let mut pipeline = parts.pipeline;
        let mut capture_writer = parts.capture_writer;
        let mut playback_renderer = parts.playback_renderer;

        // Convert rendered 44.1 kHz stereo speaker output back into delayed 48 kHz echo for mic.
        let mut spk_to_mic = MonoResampler::new(44_100, 48_000).expect("44.1k->48k test resampler");
        let mut echo_delay = VecDeque::from(vec![0.0_f32; 480]); // 10 ms acoustic delay at 48 kHz

        let mut rng = Xorshift64::new(0x0BAD_F00D_1234_5678);
        let turn_id = TurnId::new(1);

        let mut echo_only_in_energy = 0.0_f64;
        let mut echo_only_out_energy = 0.0_f64;
        let mut dt_near_energy = 0.0_f64;
        let mut dt_out_energy = 0.0_f64;
        let mut sample_idx = 0_u32;

        // 450 * 10 ms = 4.5 seconds:
        // frames 0..350: far-end playback + acoustic echo only
        // frames 350..450: far-end playback + echo + near-end speech tone
        for frame_idx in 0..450_usize {
            let tts_24k: Vec<f32> = (0..240).map(|_| rng.next_unit_f32(0.45)).collect();
            pipeline
                .write_playback(
                    turn_id,
                    &AudioChunk {
                        pcm: tts_24k,
                        sample_rate_hz: 24_000,
                    },
                )
                .expect("write_playback succeeds");

            let mut spk_44k1_stereo = vec![0.0_f32; 441 * 2];
            playback_renderer.render_interleaved(&mut spk_44k1_stereo);

            let spk_44k1_mono: Vec<f32> = spk_44k1_stereo
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| f32::midpoint(pair[0], pair[1]))
                .collect();
            let mut spk_48k_mono = Vec::new();
            spk_to_mic.process(&spk_44k1_mono, &mut spk_48k_mono);

            let mut mic_48k_stereo = Vec::with_capacity(480 * 2);
            let mut echo_48k_mono = Vec::with_capacity(480);
            let mut near_48k_mono = Vec::with_capacity(480);
            for &far_sample in &spk_48k_mono {
                echo_delay.push_back(far_sample);
                let echo = echo_delay.pop_front().unwrap_or(0.0) * 0.5;
                let near = if frame_idx >= 350 {
                    let wrapped = u16::try_from(sample_idx.checked_rem(48_000).unwrap_or(0))
                        .expect("wrapped index fits u16");
                    let t = f32::from(wrapped) / 48_000.0_f32;
                    let s = 0.30 * (core::f32::consts::TAU * 520.0 * t).sin();
                    sample_idx = sample_idx.saturating_add(1);
                    s
                } else {
                    0.0
                };
                echo_48k_mono.push(echo);
                near_48k_mono.push(near);
                let combined = echo + near;
                mic_48k_stereo.push(combined);
                mic_48k_stereo.push(combined);
            }
            capture_writer.push_f32(&mic_48k_stereo);

            if let Some(chunk) = pipeline.read_capture().expect("read_capture succeeds") {
                if (250..350).contains(&frame_idx) {
                    // 48 kHz -> 16 kHz means 3x sample count; divide energy by 3 for 16 kHz equivalent.
                    echo_only_in_energy += energy(&echo_48k_mono) / 3.0;
                    echo_only_out_energy += energy(&chunk.pcm);
                } else if frame_idx >= 370 {
                    dt_near_energy += energy(&near_48k_mono) / 3.0;
                    dt_out_energy += energy(&chunk.pcm);
                }
            }
        }

        let attenuation_db = 10.0 * (echo_only_in_energy / echo_only_out_energy.max(1e-12)).log10();
        assert!(
            attenuation_db >= 15.0,
            "expected >= 15 dB end-to-end echo attenuation, got {attenuation_db:.2} dB"
        );
        let near_ratio = dt_out_energy / dt_near_energy.max(1e-12);
        assert!(
            (0.45..=1.4).contains(&near_ratio),
            "expected near-end speech preservation during double-talk, got ratio={near_ratio:.3}"
        );
        assert_eq!(pipeline.capture_dropped_frames(), 0, "no capture drops");
        assert_eq!(pipeline.reference_dropped_frames(), 0, "no ref drops");
    }

    #[test]
    fn pipeline_flush_fences_turn_fades_and_resumes_cleanly() {
        let format = DuplexStreamFormat {
            capture_sample_rate_hz: 16_000,
            capture_channels: 1,
            playback_sample_rate_hz: 16_000,
            playback_channels: 1,
        };
        let parts = DuplexPipeline::create(
            format,
            DuplexAudioConfig {
                yield_fade_ms: 0,
                ..DuplexAudioConfig::default()
            },
        )
        .expect("pipeline constructs");
        let mut pipeline = parts.pipeline;
        let mut playback_renderer = parts.playback_renderer;

        let turn1 = TurnId::new(1);
        pipeline
            .write_playback(
                turn1,
                &AudioChunk {
                    pcm: vec![0.75_f32; 480],
                    sample_rate_hz: 16_000,
                },
            )
            .expect("turn 1 write succeeds");

        let mut warm = [0.0_f32; 40];
        playback_renderer.render_interleaved(&mut warm);
        assert!(
            warm.iter().all(|&s| (s - 0.75).abs() < 1e-6),
            "turn 1 plays initially"
        );

        pipeline.flush_playback(turn1).expect("flush succeeds");
        assert_eq!(pipeline.playback_epoch(), 2, "epoch bumped to 2");
        assert_eq!(
            pipeline.write_playback(
                turn1,
                &AudioChunk {
                    pcm: vec![0.5_f32; 160],
                    sample_rate_hz: 16_000,
                },
            ),
            Err(PortError::Cancelled),
            "cancelled turn write returns PortError::Cancelled"
        );

        let turn2 = TurnId::new(2);
        pipeline
            .write_playback(
                turn2,
                &AudioChunk {
                    pcm: vec![-0.4_f32; 160],
                    sample_rate_hz: 16_000,
                },
            )
            .expect("turn 2 write succeeds");

        // 80 samples (5 ms at 16 kHz) fade down to 0.0, then turn 2 resumes at -0.4.
        let mut after = [0.0_f32; 240];
        playback_renderer.render_interleaved(&mut after);
        assert!(after[0] > 0.6 && after[0] < 0.75, "fade begins from 0.75");
        assert!(after[79].abs() < 1e-6, "fade reaches 0.0 at 5 ms");
        assert!(
            after[80..240].iter().all(|&s| (s + 0.4).abs() < 1e-6),
            "turn 2 plays cleanly after fade with zero turn 1 bleed"
        );
    }

    #[test]
    fn split_capture_flushes_concurrent_backpressure_write_and_resets_resampler() {
        let format = DuplexStreamFormat {
            capture_sample_rate_hz: 16_000,
            capture_channels: 1,
            playback_sample_rate_hz: 48_000,
            playback_channels: 1,
        };
        let config = DuplexAudioConfig {
            default_tts_sample_rate_hz: 24_000,
            capture_ring_ms: 100,
            playback_ring_ms: 40,
            reference_ring_ms: 100,
            barge_in_fade_ms: DEFAULT_FADE_MS,
            yield_fade_ms: DEFAULT_YIELD_FADE_MS,
        };
        let parts = DuplexPipeline::create(format, config).expect("pipeline constructs");
        let (capture, mut playback) = parts.pipeline.split();
        let mut renderer = parts.playback_renderer;

        let turn1 = TurnId::new(1);
        // Leave a partial (< 240 sample) resampler block buffered from turn 1, and fill the ring.
        // Push 2400 samples (100 ms at 24 kHz -> 4800 samples at 48 kHz > 40 ms ring) on a worker
        // thread so it blocks in write_playback_with_backpressure, plus 100 partial samples first.
        playback
            .write_playback(
                turn1,
                &AudioChunk {
                    pcm: vec![0.9_f32; 100],
                    sample_rate_hz: 24_000,
                },
            )
            .expect("partial block buffered");

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let writer_handle = std::thread::spawn(move || {
            started_tx.send(()).expect("signal start");
            let started_at = Instant::now();
            let res = playback.write_playback_with_backpressure(
                turn1,
                &AudioChunk {
                    pcm: vec![0.5_f32; 2_400],
                    sample_rate_hz: 24_000,
                },
                Duration::from_secs(5),
            );
            (res, started_at.elapsed(), playback)
        });

        started_rx.recv().expect("writer thread started");
        std::thread::sleep(Duration::from_millis(20));

        // Lock-free flush from the capture half must unblock the writer immediately.
        capture
            .flush_playback(turn1)
            .expect("capture flush succeeds");
        let (write_res, elapsed, mut resumed_playback) =
            writer_handle.join().expect("writer joins cleanly");
        assert_eq!(
            write_res,
            Err(PortError::Cancelled),
            "backpressure write aborts promptly with Cancelled"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "flush must unblock backpressure write well under 500 ms (took {elapsed:?})"
        );

        // Drain stale ring samples through renderer, then write TurnId(2) zeros (240 samples -> 480 at 48k).
        // Because playback resampler automatically resets on epoch bump, TurnId(1)'s partial 0.9 block
        // must not bleed into TurnId(2).
        let mut drain_buf = [0.0_f32; 2_400];
        renderer.render_interleaved(&mut drain_buf);

        let turn2 = TurnId::new(2);
        resumed_playback
            .write_playback(
                turn2,
                &AudioChunk {
                    pcm: vec![0.0_f32; 240],
                    sample_rate_hz: 24_000,
                },
            )
            .expect("turn 2 zero block writes cleanly");
        let mut turn2_out = [0.0_f32; 480];
        renderer.render_interleaved(&mut turn2_out);
        assert!(
            turn2_out.iter().all(|&s| s.abs() < 1e-6),
            "resampler reset after epoch bump must prevent turn 1 partial sample bleed into turn 2"
        );
        assert_eq!(
            capture.last_rendered_turn_id(),
            Some(turn2),
            "capture half observes TurnId(2) rendered at DAC"
        );
    }

    #[test]
    fn pipeline_capture_ducking_and_default_soft_yield_fade_preserve_aec_reference() {
        let format = DuplexStreamFormat {
            capture_sample_rate_hz: 16_000,
            capture_channels: 1,
            playback_sample_rate_hz: 16_000,
            playback_channels: 1,
        };
        let parts = DuplexPipeline::create(format, DuplexAudioConfig::default())
            .expect("pipeline constructs");
        let (mut capture, mut playback) = parts.pipeline.split();
        let mut capture_writer = parts.capture_writer;
        let mut playback_renderer = parts.playback_renderer;

        let turn1 = TurnId::new(1);
        playback
            .write_playback(
                turn1,
                &AudioChunk {
                    pcm: vec![0.8_f32; 4_800],
                    sample_rate_hz: 16_000,
                },
            )
            .expect("turn 1 write succeeds");

        assert!(!capture.is_playback_ducked(), "starts unducked");
        capture.set_playback_ducked(true);
        assert!(capture.is_playback_ducked(), "capture sets ducked flag");

        // Render 45 ms (720 samples) so gain slews down to 0.35 * 0.8 = 0.28.
        let mut warm = [0.0_f32; 720];
        playback_renderer.render_interleaved(&mut warm);
        assert!(
            (warm[719] - 0.8_f32 * DEFAULT_DUCK_GAIN).abs() < 1e-4,
            "ducked pipeline output reaches 0.28"
        );

        // Flush while ducked: default 160 ms yield fade smoothly fades 2560 samples from 0.28 to 0.0
        // and clears ducking flag without swelling.
        capture.flush_playback(turn1).expect("flush succeeds");
        assert!(!capture.is_playback_ducked(), "flush clears ducked flag");

        let mut yield_buf = [0.0_f32; 2_640];
        playback_renderer.render_interleaved(&mut yield_buf);
        assert!(
            yield_buf[0] <= 0.8_f32 * DEFAULT_DUCK_GAIN + 1e-4 && yield_buf[0] > 0.27_f32,
            "yield fade begins from ducked amplitude without swelling"
        );
        assert!(
            yield_buf[2_559].abs() < 1e-6,
            "yield fade reaches 0.0 at 160 ms"
        );
        assert!(
            yield_buf[2_560..].iter().all(|&s| s == 0.0_f32),
            "post-yield silence is 0.0"
        );

        // Feed matching capture frames so capture.read_capture drains mirrored AEC reference continuously.
        capture_writer.push_f32(&vec![0.0_f32; 3_360]);
        let cap_chunk = capture
            .read_capture()
            .expect("capture read succeeds")
            .expect("capture chunk emitted after AEC reference drain");
        assert_eq!(cap_chunk.pcm.len(), 3_360, "continuous AEC capture output");
        assert_eq!(capture.reference_dropped_frames(), 0, "no ref drops");
    }
}
