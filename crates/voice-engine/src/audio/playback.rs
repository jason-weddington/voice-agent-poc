//! Lock-free, epoch-fenced speaker playback with smooth ducking, soft yield fade, 5 ms de-click
//! fallback, and reference mirroring.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rtrb::{Consumer, Producer, RingBuffer};
use voice_core::TurnId;
use voice_core::ports::PortError;

/// Default linear de-click fade-out duration in milliseconds when audio stops or runs dry.
pub const DEFAULT_FADE_MS: u16 = 5;
/// Default playback gain multiplier while potential barge-in ducking is active.
pub const DEFAULT_DUCK_GAIN: f32 = 0.35;
/// Default linear gain slew duration in milliseconds when ducking or restoring playback.
pub const DEFAULT_DUCK_RAMP_MS: u16 = 40;
/// Default soft yield fade-out duration in milliseconds over queued audio on confirmed barge-in.
pub const DEFAULT_YIELD_FADE_MS: u16 = 160;

/// Maximum channel count tracked individually during per-channel fade-out.
const MAX_FADE_CHANNELS: usize = 8;

/// Sample tagged with the monotonic playback epoch and turn ID under which it was enqueued.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TaggedSample {
    /// Normalized PCM sample value in `[-1.0, 1.0]`.
    pub sample: f32,
    /// Monotonic playback epoch active when this sample was queued.
    pub epoch: u64,
    /// Raw [`TurnId`] value that produced this sample (`0` if untagged).
    pub turn_id: u64,
}

/// Computes the number of fade-out frames for `sample_rate_hz` and `fade_ms` (at least 1 when `fade_ms > 0`).
#[must_use]
pub fn fade_out_frames(sample_rate_hz: u32, fade_ms: u16) -> u16 {
    if fade_ms == 0 || sample_rate_hz == 0 {
        return 0;
    }
    let frames_u64 = u64::from(sample_rate_hz)
        .saturating_mul(u64::from(fade_ms))
        .saturating_div(1_000)
        .clamp(1, u64::from(u16::MAX));
    u16::try_from(frames_u64).unwrap_or(u16::MAX)
}

/// Shared lock-free coordination state between playback writer and audio output callback.
#[derive(Debug)]
pub struct PlaybackShared {
    playback_epoch: AtomicU64,
    playback_ducked: AtomicBool,
    has_cancelled_turn: AtomicBool,
    cancelled_turn_watermark: AtomicU64,
    ref_dropped_frames: AtomicU64,
    last_rendered_turn_id: AtomicU64,
    enqueued_samples: AtomicU64,
    consumed_samples: AtomicU64,
}

impl PlaybackShared {
    /// Creates initial playback coordination state starting at epoch `1`.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            playback_epoch: AtomicU64::new(1),
            playback_ducked: AtomicBool::new(false),
            has_cancelled_turn: AtomicBool::new(false),
            cancelled_turn_watermark: AtomicU64::new(0),
            ref_dropped_frames: AtomicU64::new(0),
            last_rendered_turn_id: AtomicU64::new(0),
            enqueued_samples: AtomicU64::new(0),
            consumed_samples: AtomicU64::new(0),
        }
    }

    /// Returns the most recent non-zero [`TurnId`] actively rendered at the DAC, if any.
    #[must_use]
    pub fn last_rendered_turn_id(&self) -> Option<TurnId> {
        match self.last_rendered_turn_id.load(Ordering::Acquire) {
            0 => None,
            raw => Some(TurnId::new(raw)),
        }
    }

    /// Returns the cumulative number of interleaved samples pushed into the speaker ring.
    #[must_use]
    pub fn enqueued_samples(&self) -> u64 {
        self.enqueued_samples.load(Ordering::Acquire)
    }

    /// Returns the cumulative number of interleaved samples popped or drained from the speaker ring.
    #[must_use]
    pub fn consumed_samples(&self) -> u64 {
        self.consumed_samples.load(Ordering::Acquire)
    }

    /// Returns `true` when every enqueued sample has been rendered or drained by the output callback.
    #[must_use]
    pub fn is_playback_drained(&self) -> bool {
        self.consumed_samples() >= self.enqueued_samples()
    }

    /// Returns the current monotonic playback epoch.
    #[must_use]
    pub fn playback_epoch(&self) -> u64 {
        self.playback_epoch.load(Ordering::Acquire)
    }

    /// Sets whether active playback should smoothly duck toward [`DEFAULT_DUCK_GAIN`].
    pub fn set_playback_ducked(&self, ducked: bool) {
        self.playback_ducked.store(ducked, Ordering::Release);
    }

    /// Returns `true` when playback ducking is currently requested.
    #[must_use]
    pub fn is_playback_ducked(&self) -> bool {
        self.playback_ducked.load(Ordering::Acquire)
    }

    /// Returns `true` if `turn_id` is at or below the cancelled turn watermark.
    #[must_use]
    pub fn is_turn_cancelled(&self, turn_id: TurnId) -> bool {
        if !self.has_cancelled_turn.load(Ordering::Acquire) {
            return false;
        }
        turn_id.get() <= self.cancelled_turn_watermark.load(Ordering::Acquire)
    }

    /// Returns the highest flushed [`TurnId`] watermark, if any turn has been flushed.
    #[must_use]
    pub fn cancelled_watermark(&self) -> Option<TurnId> {
        if !self.has_cancelled_turn.load(Ordering::Acquire) {
            return None;
        }
        Some(TurnId::new(
            self.cancelled_turn_watermark.load(Ordering::Acquire),
        ))
    }

    /// Advances the cancelled turn watermark to at least `turn_id`, bumps the playback epoch,
    /// and clears any active ducking flag after the epoch bump.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if the internal `u64` epoch counter overflows.
    pub fn flush_turn(&self, turn_id: TurnId) -> Result<u64, PortError> {
        // Advance watermark before setting `has_cancelled_turn` so Acquire readers
        // observing `true` also observe the updated watermark (including TurnId(0)).
        let _: u64 = self
            .cancelled_turn_watermark
            .fetch_max(turn_id.get(), Ordering::AcqRel);
        self.has_cancelled_turn.store(true, Ordering::Release);

        let new_epoch = self
            .playback_epoch
            .try_update(Ordering::AcqRel, Ordering::Acquire, |epoch| {
                epoch.checked_add(1)
            })
            .map(|prev| prev.saturating_add(1))
            .map_err(|_| PortError::Failed("playback epoch counter overflow".to_owned()))?;
        self.playback_ducked.store(false, Ordering::Release);
        Ok(new_epoch)
    }

    /// Returns the number of mono reference frames dropped because the reference ring was full.
    #[must_use]
    pub fn ref_dropped_frames(&self) -> u64 {
        self.ref_dropped_frames.load(Ordering::Relaxed)
    }
}

impl Default for PlaybackShared {
    fn default() -> Self {
        Self::new()
    }
}

/// Producer side of the epoch-tagged speaker ring buffer.
#[derive(Debug)]
pub struct PlaybackWriter {
    speaker_tx: Producer<TaggedSample>,
    shared: Arc<PlaybackShared>,
    channels: u16,
}

impl PlaybackWriter {
    /// Returns the number of interleaved output channels.
    #[must_use]
    pub const fn channels(&self) -> u16 {
        self.channels
    }

    /// Returns the shared lock-free coordination state.
    #[must_use]
    pub const fn shared(&self) -> &Arc<PlaybackShared> {
        &self.shared
    }

    /// Returns the most recent non-zero [`TurnId`] rendered at the DAC, if any.
    #[must_use]
    pub fn last_rendered_turn_id(&self) -> Option<TurnId> {
        self.shared.last_rendered_turn_id()
    }

    /// Returns the cumulative number of interleaved samples pushed into the speaker ring.
    #[must_use]
    pub fn enqueued_samples(&self) -> u64 {
        self.shared.enqueued_samples()
    }

    /// Returns the cumulative number of interleaved samples popped or drained from the speaker ring.
    #[must_use]
    pub fn consumed_samples(&self) -> u64 {
        self.shared.consumed_samples()
    }

    /// Returns `true` if `turn_id` has been fenced by an earlier or equal flush.
    #[must_use]
    pub fn is_turn_cancelled(&self, turn_id: TurnId) -> bool {
        self.shared.is_turn_cancelled(turn_id)
    }

    /// Returns the active playback epoch.
    #[must_use]
    pub fn playback_epoch(&self) -> u64 {
        self.shared.playback_epoch()
    }

    /// Enqueues interleaved `f32` frames for `turn_id` without blocking.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Cancelled`] if `turn_id` is cancelled, [`PortError::Unavailable`] if
    /// the consumer dropped, or [`PortError::Failed`] if `interleaved` is misaligned or the ring
    /// lacks capacity.
    pub fn write_interleaved_nonblocking(
        &mut self,
        turn_id: TurnId,
        interleaved: &[f32],
    ) -> Result<(), PortError> {
        if self.shared.is_turn_cancelled(turn_id) {
            return Err(PortError::Cancelled);
        }
        let ch_count = usize::from(self.channels);
        if interleaved.len().checked_rem(ch_count) != Some(0) {
            return Err(PortError::Failed(format!(
                "interleaved playback length {} is not divisible by {} channels",
                interleaved.len(),
                self.channels
            )));
        }
        if self.speaker_tx.is_abandoned() {
            return Err(PortError::Unavailable(
                "playback audio consumer closed".to_owned(),
            ));
        }
        if interleaved.is_empty() {
            return Ok(());
        }

        let epoch = self.shared.playback_epoch();
        if self.shared.is_turn_cancelled(turn_id) {
            return Err(PortError::Cancelled);
        }

        if self.speaker_tx.slots() < interleaved.len() {
            return Err(PortError::Failed("playback ring buffer is full".to_owned()));
        }

        let raw_turn_id = turn_id.get();
        for &sample in interleaved {
            if self.shared.is_turn_cancelled(turn_id) {
                return Err(PortError::Cancelled);
            }
            let _: u64 = self.shared.enqueued_samples.fetch_add(1, Ordering::AcqRel);
            if self
                .speaker_tx
                .push(TaggedSample {
                    sample,
                    epoch,
                    turn_id: raw_turn_id,
                })
                .is_err()
            {
                let _: u64 = self.shared.enqueued_samples.fetch_sub(1, Ordering::AcqRel);
                return Err(PortError::Failed(
                    "playback ring buffer became full while writing".to_owned(),
                ));
            }
        }
        Ok(())
    }

    /// Enqueues interleaved `f32` frames for `turn_id`, waiting up to `max_wait` for ring space
    /// while aborting immediately on cancellation.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Cancelled`] on barge-in flush, [`PortError::Unavailable`] if the
    /// consumer closed, or [`PortError::Failed`] on alignment error or write timeout.
    pub fn write_interleaved_with_backpressure(
        &mut self,
        turn_id: TurnId,
        interleaved: &[f32],
        max_wait: Duration,
    ) -> Result<(), PortError> {
        if self.shared.is_turn_cancelled(turn_id) {
            return Err(PortError::Cancelled);
        }
        let ch_count = usize::from(self.channels);
        if interleaved.len().checked_rem(ch_count) != Some(0) {
            return Err(PortError::Failed(format!(
                "interleaved playback length {} is not divisible by {} channels",
                interleaved.len(),
                self.channels
            )));
        }
        if self.speaker_tx.is_abandoned() {
            return Err(PortError::Unavailable(
                "playback audio consumer closed".to_owned(),
            ));
        }
        if interleaved.is_empty() {
            return Ok(());
        }

        let epoch = self.shared.playback_epoch();
        if self.shared.is_turn_cancelled(turn_id) {
            return Err(PortError::Cancelled);
        }

        let raw_turn_id = turn_id.get();
        let deadline = Instant::now().checked_add(max_wait);
        let mut offset = 0_usize;

        while offset < interleaved.len() {
            if self.shared.is_turn_cancelled(turn_id) {
                return Err(PortError::Cancelled);
            }
            if self.speaker_tx.is_abandoned() {
                return Err(PortError::Unavailable(
                    "playback audio consumer closed".to_owned(),
                ));
            }

            let available_slots = self.speaker_tx.slots();
            let available_frames = available_slots.checked_div(ch_count).unwrap_or(0);
            let remaining = interleaved.len().saturating_sub(offset);
            let remaining_frames = remaining.checked_div(ch_count).unwrap_or(0);
            let frames_to_write = available_frames.min(remaining_frames);

            if frames_to_write > 0 {
                let sample_count = frames_to_write.saturating_mul(ch_count);
                let end = offset.saturating_add(sample_count);
                if let Some(slice) = interleaved.get(offset..end) {
                    for &sample in slice {
                        let _: u64 = self.shared.enqueued_samples.fetch_add(1, Ordering::AcqRel);
                        if self
                            .speaker_tx
                            .push(TaggedSample {
                                sample,
                                epoch,
                                turn_id: raw_turn_id,
                            })
                            .is_err()
                        {
                            let _: u64 =
                                self.shared.enqueued_samples.fetch_sub(1, Ordering::AcqRel);
                            return Err(PortError::Failed(
                                "playback ring buffer write failed unexpectedly".to_owned(),
                            ));
                        }
                    }
                    offset = end;
                    continue;
                }
            }

            if let Some(limit) = deadline
                && Instant::now() >= limit
            {
                return Err(PortError::Failed(
                    "timed out waiting for playback ring buffer space".to_owned(),
                ));
            }
            thread::sleep(Duration::from_millis(1));
        }

        Ok(())
    }

    /// Fences `turn_id` and bumps the atomic playback epoch so queued stale audio fades and drains.
    ///
    /// # Errors
    ///
    /// Propagates epoch overflow from [`PlaybackShared::flush_turn`].
    pub fn flush_playback(&self, turn_id: TurnId) -> Result<u64, PortError> {
        self.shared.flush_turn(turn_id)
    }
}

/// Real-time-safe audio output consumer applying smooth gain ducking, soft yield fade on barge-in,
/// 5 ms de-click fallback, and mirroring rendered mono samples to the AEC render-reference ring.
#[derive(Debug)]
pub struct PlaybackRenderer {
    speaker_rx: Consumer<TaggedSample>,
    ref_tx: Producer<f32>,
    shared: Arc<PlaybackShared>,
    channels: u16,
    sample_rate_hz: u32,
    observed_epoch: u64,
    fade_total_frames: u16,
    fade_remaining_frames: u16,
    fade_start_channels: [f32; MAX_FADE_CHANNELS],
    fade_start_mono: f32,
    yield_fade_total_frames: u16,
    yield_fade_remaining_frames: u16,
    yield_fade_start_gain: f32,
    current_gain: f32,
    duck_slew_per_frame: f32,
    last_rendered_channels: [f32; MAX_FADE_CHANNELS],
    last_rendered_mono: f32,
    last_reported_turn_id: u64,
    active_output: bool,
}

impl PlaybackRenderer {
    /// Returns the configured output sample rate in hertz.
    #[must_use]
    pub const fn sample_rate_hz(&self) -> u32 {
        self.sample_rate_hz
    }

    /// Returns the configured output channel count.
    #[must_use]
    pub const fn channels(&self) -> u16 {
        self.channels
    }

    /// Returns the last playback epoch observed by this renderer.
    #[must_use]
    pub const fn observed_epoch(&self) -> u64 {
        self.observed_epoch
    }

    /// Returns the configured de-click fade-out ramp length in frames.
    #[must_use]
    pub const fn fade_total_frames(&self) -> u16 {
        self.fade_total_frames
    }

    /// Returns the configured soft yield fade-out length in frames.
    #[must_use]
    pub const fn yield_fade_total_frames(&self) -> u16 {
        self.yield_fade_total_frames
    }

    /// Returns the current linear playback gain multiplier.
    #[must_use]
    pub const fn current_gain(&self) -> f32 {
        self.current_gain
    }

    fn target_gain(&self) -> f32 {
        if self.shared.is_playback_ducked() {
            DEFAULT_DUCK_GAIN
        } else {
            1.0_f32
        }
    }

    fn reset_gain_to_target(&mut self) {
        self.current_gain = self.target_gain();
    }

    fn step_gain(&mut self, target: f32) -> f32 {
        if self.current_gain > target {
            self.current_gain = (self.current_gain - self.duck_slew_per_frame).max(target);
        } else if self.current_gain < target {
            self.current_gain = (self.current_gain + self.duck_slew_per_frame).min(target);
        }
        self.current_gain
    }

    const fn start_declick_fade(&mut self) {
        self.fade_start_channels = self.last_rendered_channels;
        self.fade_start_mono = self.last_rendered_mono;
        self.fade_remaining_frames = self.fade_total_frames;
    }

    fn on_epoch_bump(&mut self, current_epoch: u64) {
        self.observed_epoch = current_epoch;
        if self.active_output && self.yield_fade_total_frames > 0 {
            self.yield_fade_start_gain = self.current_gain;
            self.yield_fade_remaining_frames = self.yield_fade_total_frames;
            self.fade_remaining_frames = 0;
        } else {
            self.yield_fade_remaining_frames = 0;
            self.drain_stale_samples();
            if self.active_output && self.fade_total_frames > 0 {
                self.start_declick_fade();
            } else {
                self.fade_remaining_frames = 0;
                self.reset_gain_to_target();
            }
        }
    }

    fn drain_stale_samples(&mut self) {
        let mut popped = 0_u64;
        while let Ok(head) = self.speaker_rx.peek() {
            if head.epoch < self.observed_epoch {
                if self.speaker_rx.pop().is_err() {
                    break;
                }
                popped = popped.saturating_add(1);
            } else {
                break;
            }
        }
        if popped > 0 {
            let _: u64 = self
                .shared
                .consumed_samples
                .fetch_add(popped, Ordering::Release);
        }
    }

    fn mirror_mono_reference(&mut self, mono: f32) {
        if self.ref_tx.push(mono).is_err() {
            let _: u64 = self
                .shared
                .ref_dropped_frames
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    fn try_render_yield_fade_frame<S, F>(
        &mut self,
        frame_out: &mut [S],
        inv_channels: f32,
        convert: &mut F,
    ) -> Option<u64>
    where
        F: FnMut(f32) -> S,
    {
        if !self
            .speaker_rx
            .peek()
            .is_ok_and(|head| head.epoch < self.observed_epoch)
        {
            self.yield_fade_remaining_frames = 0;
            if self.active_output && self.fade_total_frames > 0 {
                self.start_declick_fade();
            } else {
                self.active_output = false;
                self.reset_gain_to_target();
            }
            return None;
        }

        self.yield_fade_remaining_frames = self.yield_fade_remaining_frames.saturating_sub(1);
        let gain = self.yield_fade_start_gain
            * (f32::from(self.yield_fade_remaining_frames)
                / f32::from(self.yield_fade_total_frames));
        let mut mono_sum = 0.0_f32;
        let mut any_nonzero = false;
        let mut popped = 0_u64;

        for (ch_idx, dst) in frame_out.iter_mut().enumerate() {
            let raw = if self
                .speaker_rx
                .peek()
                .is_ok_and(|head| head.epoch < self.observed_epoch)
            {
                match self.speaker_rx.pop() {
                    Ok(tagged) => {
                        popped = popped.saturating_add(1);
                        tagged.sample
                    }
                    Err(_) => 0.0_f32,
                }
            } else {
                0.0_f32
            };
            let sample = raw * gain;
            if sample != 0.0_f32 {
                any_nonzero = true;
            }
            *dst = convert(sample);
            if let Some(slot) = self.last_rendered_channels.get_mut(ch_idx) {
                *slot = sample;
            }
            mono_sum += sample;
        }

        let mono = mono_sum * inv_channels;
        self.last_rendered_mono = mono;
        self.current_gain = gain;
        self.active_output = any_nonzero;
        self.mirror_mono_reference(mono);

        if self.yield_fade_remaining_frames == 0 {
            self.drain_stale_samples();
            self.active_output = false;
            self.reset_gain_to_target();
        }
        Some(popped)
    }

    fn render_declick_fade_frame<S, F>(
        &mut self,
        frame_out: &mut [S],
        inv_channels: f32,
        convert: &mut F,
    ) where
        F: FnMut(f32) -> S,
    {
        self.fade_remaining_frames = self.fade_remaining_frames.saturating_sub(1);
        let gain = f32::from(self.fade_remaining_frames) / f32::from(self.fade_total_frames);
        let mut mono_sum = 0.0_f32;
        for (ch_idx, dst) in frame_out.iter_mut().enumerate() {
            let start = self
                .fade_start_channels
                .get(ch_idx)
                .copied()
                .unwrap_or(self.fade_start_mono);
            let sample = start * gain;
            *dst = convert(sample);
            if let Some(slot) = self.last_rendered_channels.get_mut(ch_idx) {
                *slot = sample;
            }
            mono_sum += sample;
        }
        let mono = mono_sum * inv_channels;
        self.last_rendered_mono = mono;
        if self.fade_remaining_frames == 0 {
            self.active_output = false;
            self.reset_gain_to_target();
        }
        self.mirror_mono_reference(mono);
    }

    /// Renders `output` interleaved samples in a lock-free, allocation-free pass.
    ///
    /// Applies smooth gain slewing when ducking is toggled, plays and softly fades queued stale
    /// audio to `0.0` over `yield_fade_total_frames` on epoch bump (falling back to the 5 ms
    /// de-click ramp when stale audio runs dry or `yield_fade_ms == 0`), and mirrors every
    /// rendered post-gain/post-fade mono frame to the reference ring without blocking.
    pub fn render_into<S, F>(&mut self, output: &mut [S], mut convert: F)
    where
        F: FnMut(f32) -> S,
    {
        let current_epoch = self.shared.playback_epoch.load(Ordering::Acquire);
        if current_epoch != self.observed_epoch {
            self.on_epoch_bump(current_epoch);
        }

        let ch_count = usize::from(self.channels);
        if ch_count == 0 {
            return;
        }
        let inv_channels = 1.0_f32 / f32::from(self.channels);
        let mut popped_samples = 0_u64;

        for frame_out in output.chunks_exact_mut(ch_count) {
            if self.yield_fade_remaining_frames > 0
                && let Some(popped) =
                    self.try_render_yield_fade_frame(frame_out, inv_channels, &mut convert)
            {
                popped_samples = popped_samples.saturating_add(popped);
                continue;
            }

            if self.fade_remaining_frames > 0 {
                self.render_declick_fade_frame(frame_out, inv_channels, &mut convert);
                continue;
            }

            self.drain_stale_samples();
            let target_gain = self.target_gain();
            let gain = self.step_gain(target_gain);
            if self.speaker_rx.slots() >= ch_count {
                let mut mono_sum = 0.0_f32;
                let mut any_nonzero = false;
                for (ch_idx, dst) in frame_out.iter_mut().enumerate() {
                    let raw = match self.speaker_rx.pop() {
                        Ok(tagged) => {
                            popped_samples = popped_samples.saturating_add(1);
                            if tagged.epoch >= self.observed_epoch {
                                if tagged.turn_id != 0
                                    && tagged.turn_id != self.last_reported_turn_id
                                {
                                    self.last_reported_turn_id = tagged.turn_id;
                                    self.shared
                                        .last_rendered_turn_id
                                        .store(tagged.turn_id, Ordering::Release);
                                }
                                tagged.sample
                            } else {
                                0.0_f32
                            }
                        }
                        Err(_) => 0.0_f32,
                    };
                    let sample = raw * gain;
                    if sample != 0.0_f32 {
                        any_nonzero = true;
                    }
                    *dst = convert(sample);
                    if let Some(slot) = self.last_rendered_channels.get_mut(ch_idx) {
                        *slot = sample;
                    }
                    mono_sum += sample;
                }
                let mono = mono_sum * inv_channels;
                self.last_rendered_mono = mono;
                self.active_output = any_nonzero;
                self.mirror_mono_reference(mono);
            } else {
                for (ch_idx, dst) in frame_out.iter_mut().enumerate() {
                    *dst = convert(0.0_f32);
                    if let Some(slot) = self.last_rendered_channels.get_mut(ch_idx) {
                        *slot = 0.0_f32;
                    }
                }
                self.last_rendered_mono = 0.0_f32;
                self.active_output = false;
                self.mirror_mono_reference(0.0_f32);
            }
        }

        if popped_samples > 0 {
            let _: u64 = self
                .shared
                .consumed_samples
                .fetch_add(popped_samples, Ordering::Release);
        }
    }

    /// Convenience wrapper rendering directly into an interleaved `f32` output buffer.
    pub fn render_interleaved(&mut self, output: &mut [f32]) {
        self.render_into(output, |sample| sample);
    }
}

/// Creates a matched playback ring pair, reference ring consumer, and shared atomic coordination state.
///
/// # Errors
///
/// Returns [`PortError::Failed`] if `sample_rate_hz`, `channels`, `speaker_capacity_frames`, or
/// `ref_capacity_frames` is zero.
pub fn playback_channel(
    sample_rate_hz: u32,
    channels: u16,
    speaker_capacity_frames: usize,
    ref_capacity_frames: usize,
    fade_ms: u16,
    yield_fade_ms: u16,
) -> Result<
    (
        PlaybackWriter,
        PlaybackRenderer,
        Consumer<f32>,
        Arc<PlaybackShared>,
    ),
    PortError,
> {
    if sample_rate_hz == 0 {
        return Err(PortError::Failed(
            "playback sample rate must be positive".to_owned(),
        ));
    }
    if channels == 0 {
        return Err(PortError::Failed(
            "playback channel count must be at least 1".to_owned(),
        ));
    }
    if speaker_capacity_frames == 0 || ref_capacity_frames == 0 {
        return Err(PortError::Failed(
            "ring buffer capacities must be positive".to_owned(),
        ));
    }

    let speaker_capacity_samples = speaker_capacity_frames
        .checked_mul(usize::from(channels))
        .ok_or_else(|| PortError::Failed("speaker ring capacity overflow".to_owned()))?;
    let (speaker_tx, speaker_rx) = RingBuffer::new(speaker_capacity_samples);
    let (ref_tx, ref_rx) = RingBuffer::new(ref_capacity_frames);
    let shared = Arc::new(PlaybackShared::new());

    let writer = PlaybackWriter {
        speaker_tx,
        shared: Arc::clone(&shared),
        channels,
    };

    let duck_ramp_frames = fade_out_frames(sample_rate_hz, DEFAULT_DUCK_RAMP_MS).max(1);
    let duck_slew_per_frame = (1.0_f32 - DEFAULT_DUCK_GAIN) / f32::from(duck_ramp_frames);

    let renderer = PlaybackRenderer {
        speaker_rx,
        ref_tx,
        shared: Arc::clone(&shared),
        channels,
        sample_rate_hz,
        observed_epoch: shared.playback_epoch(),
        fade_total_frames: fade_out_frames(sample_rate_hz, fade_ms),
        fade_remaining_frames: 0,
        fade_start_channels: [0.0_f32; MAX_FADE_CHANNELS],
        fade_start_mono: 0.0_f32,
        yield_fade_total_frames: fade_out_frames(sample_rate_hz, yield_fade_ms),
        yield_fade_remaining_frames: 0,
        yield_fade_start_gain: 1.0_f32,
        current_gain: 1.0_f32,
        duck_slew_per_frame,
        last_rendered_channels: [0.0_f32; MAX_FADE_CHANNELS],
        last_rendered_mono: 0.0_f32,
        last_reported_turn_id: 0,
        active_output: false,
    };

    Ok((writer, renderer, ref_rx, shared))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain_ref(rx: &mut Consumer<f32>) -> Vec<f32> {
        let mut out = Vec::new();
        while let Ok(sample) = rx.pop() {
            out.push(sample);
        }
        out
    }

    #[test]
    fn fade_out_ramp_is_monotonic_and_drops_stale_epoch_bleed() {
        // 16 kHz mono: 5 ms = 80 fade frames, yield_fade_ms = 0 for instant de-click fade.
        let (mut writer, mut renderer, mut ref_rx, shared) =
            playback_channel(16_000, 1, 2_000, 2_000, DEFAULT_FADE_MS, 0)
                .expect("playback channel constructs");
        assert_eq!(
            renderer.fade_total_frames(),
            80,
            "5 ms at 16 kHz is 80 frames"
        );

        // Enqueue 400 samples (25 ms) at 0.8 on TurnId(1).
        writer
            .write_interleaved_nonblocking(TurnId::new(1), &[0.8_f32; 400])
            .expect("enqueue turn 1 succeeds");

        // Render first 80 samples so output is active at 0.8.
        let mut warm = [0.0_f32; 80];
        renderer.render_interleaved(&mut warm);
        assert!(
            warm.iter().all(|&s| (s - 0.8).abs() < 1e-6),
            "initial playback outputs active 0.8 samples"
        );
        drop(drain_ref(&mut ref_rx));

        // Flush TurnId(1) while 320 samples remain queued.
        let new_epoch = writer
            .flush_playback(TurnId::new(1))
            .expect("flush succeeds");
        assert_eq!(new_epoch, 2, "epoch bumps to 2");

        // Next callback renders 160 samples (10 ms): first 80 fade monotonically to 0.0, rest 0.0.
        let mut post_flush = [9.0_f32; 160];
        renderer.render_interleaved(&mut post_flush);

        for idx in 0..80_usize {
            let expected_gain =
                f32::from(u16::try_from(79_usize.saturating_sub(idx)).expect("fits")) / 80.0_f32;
            let expected = 0.8_f32 * expected_gain;
            assert!(
                (post_flush[idx] - expected).abs() < 1e-6,
                "fade sample {idx} mismatch: got {}, expected {expected}",
                post_flush[idx]
            );
            if idx > 0 {
                assert!(
                    post_flush[idx] < post_flush[idx.saturating_sub(1)],
                    "fade ramp must strictly decrease at idx {idx}"
                );
            }
        }
        assert!(
            post_flush[79].abs() < 1e-6,
            "final fade frame must reach exact 0.0"
        );
        assert!(
            post_flush[80..].iter().all(|&s| s == 0.0_f32),
            "post-fade output must have zero stale-epoch bleed"
        );
        assert_eq!(
            shared.ref_dropped_frames(),
            0,
            "no reference drops expected"
        );
    }

    #[test]
    fn epoch_bump_resumes_cleanly_on_next_turn_without_bleed() {
        // 24 kHz mono: 5 ms = 120 fade frames, yield_fade_ms = 0 for instant de-click fade.
        let (mut writer, mut renderer, mut ref_rx, _) =
            playback_channel(24_000, 1, 2_000, 2_000, DEFAULT_FADE_MS, 0)
                .expect("playback channel constructs");
        assert_eq!(
            renderer.fade_total_frames(),
            120,
            "5 ms at 24 kHz is 120 frames"
        );

        writer
            .write_interleaved_nonblocking(TurnId::new(1), &[0.6_f32; 500])
            .expect("enqueue turn 1");
        let mut active = [0.0_f32; 20];
        renderer.render_interleaved(&mut active);
        drop(drain_ref(&mut ref_rx));

        // Flush turn 1 and immediately queue turn 2 audio before the next callback runs.
        let _: u64 = writer.flush_playback(TurnId::new(1)).expect("flush turn 1");
        writer
            .write_interleaved_nonblocking(TurnId::new(2), &[-0.5_f32; 100])
            .expect("enqueue turn 2");

        // Render 220 frames: first 120 frames complete fade-out from 0.6 to 0.0,
        // next 100 frames immediately play TurnId(2)'s -0.5 with zero TurnId(1) bleed.
        let mut post_flush_pcm = [0.0_f32; 220];
        renderer.render_interleaved(&mut post_flush_pcm);

        assert!(
            post_flush_pcm[0] > 0.5 && post_flush_pcm[0] < 0.6,
            "fade begins from 0.6"
        );
        assert!(
            post_flush_pcm[119].abs() < 1e-6,
            "120th frame completes fade to 0.0"
        );
        assert!(
            post_flush_pcm[120..220]
                .iter()
                .all(|&s| (s + 0.5).abs() < 1e-6),
            "TurnId(2) resumes cleanly at -0.5 right after fade completes"
        );
        let mirrored = drain_ref(&mut ref_rx);
        assert_eq!(
            mirrored.len(),
            220,
            "reference mirrors all 220 rendered frames"
        );
        assert!(
            mirrored[120..220].iter().all(|&s| (s + 0.5).abs() < 1e-6),
            "mirrored reference reflects resumed epoch-2 audio"
        );
    }

    #[test]
    fn reference_mirroring_covers_normal_fade_underrun_and_overflow() {
        // Stereo 16 kHz (80 fade frames), bounded reference ring of only 64 frames.
        let (mut writer, mut renderer, mut ref_rx, shared) =
            playback_channel(16_000, 2, 1_000, 64, DEFAULT_FADE_MS, 0)
                .expect("playback channel constructs");

        // 1. Normal stereo playback: L=0.8, R=0.2 -> mono=0.5.
        let stereo_frames: Vec<f32> = std::iter::repeat_n([0.8_f32, 0.2_f32], 30)
            .flatten()
            .collect();
        writer
            .write_interleaved_nonblocking(TurnId::new(1), &stereo_frames)
            .expect("write stereo succeeds");

        // Render 40 frames (30 queued + 10 underrun silence).
        let mut out = vec![0.0_f32; 80];
        renderer.render_interleaved(&mut out);
        let ref_samples = drain_ref(&mut ref_rx);
        assert_eq!(ref_samples.len(), 40, "all 40 frames mirrored");
        assert!(
            ref_samples[..30].iter().all(|&s| (s - 0.5).abs() < 1e-6),
            "normal stereo playback mirrors exact mono average 0.5"
        );
        assert!(
            ref_samples[30..].iter().all(|&s| s == 0.0_f32),
            "underrun mirrors exact 0.0 silence"
        );

        // 2. Fade-out mirroring: play active audio, flush, render 80 frames (within 64-cap? drain after 40+40).
        writer
            .write_interleaved_nonblocking(TurnId::new(2), &vec![0.4_f32; 160])
            .expect("write turn 2 succeeds");
        let mut warm = vec![0.0_f32; 20]; // 10 stereo frames
        renderer.render_interleaved(&mut warm);
        drop(drain_ref(&mut ref_rx));

        let _: u64 = writer.flush_playback(TurnId::new(2)).expect("flush turn 2");
        let mut faded_part = vec![0.0_f32; 80]; // 40 stereo frames (< 64 ref cap)
        renderer.render_interleaved(&mut faded_part);
        let faded_ref = drain_ref(&mut ref_rx);
        assert_eq!(faded_ref.len(), 40, "40 fade frames mirrored");
        for (idx, &r) in faded_ref.iter().enumerate() {
            let left = faded_part[idx.saturating_mul(2)];
            assert!(
                (r - left).abs() < 1e-6,
                "mirrored fade frame {idx} matches rendered fade sample"
            );
        }

        // 3. Overflow when reference consumer lags: render 100 frames into 64-frame ref ring.
        assert_eq!(shared.ref_dropped_frames(), 0, "zero drops so far");
        let mut overflow_out = vec![0.0_f32; 200]; // 100 stereo frames
        renderer.render_interleaved(&mut overflow_out);
        assert_eq!(
            shared.ref_dropped_frames(),
            36,
            "64 frames fit in bounded ref ring and remaining 36 drop without blocking"
        );
        assert_eq!(drain_ref(&mut ref_rx).len(), 64, "64 ref frames readable");
    }

    #[test]
    fn turn_fencing_rejects_flushed_and_earlier_turns_and_allows_newer_turns() {
        let (mut writer, mut renderer, _ref_rx, shared) =
            playback_channel(16_000, 1, 512, 512, DEFAULT_FADE_MS, 0)
                .expect("playback channel constructs");

        assert!(
            !writer.is_turn_cancelled(TurnId::new(0)),
            "no turn cancelled initially"
        );
        assert_eq!(
            shared.cancelled_watermark(),
            None,
            "watermark initially absent"
        );

        // Flushing TurnId(0) sets watermark to 0 cleanly.
        let epoch_after_zero = writer
            .flush_playback(TurnId::new(0))
            .expect("flush TurnId(0)");
        assert_eq!(epoch_after_zero, 2, "epoch bumps from 1 to 2");
        assert_eq!(
            shared.cancelled_watermark(),
            Some(TurnId::new(0)),
            "watermark tracks TurnId(0)"
        );
        assert_eq!(
            writer.write_interleaved_nonblocking(TurnId::new(0), &[0.5_f32; 16]),
            Err(PortError::Cancelled),
            "TurnId(0) rejected after flush(0)"
        );

        // Advance watermark to TurnId(3).
        let epoch_after_three = writer
            .flush_playback(TurnId::new(3))
            .expect("flush TurnId(3)");
        assert_eq!(epoch_after_three, 3, "epoch bumps to 3");
        assert_eq!(
            writer.write_interleaved_nonblocking(TurnId::new(3), &[0.5_f32; 16]),
            Err(PortError::Cancelled),
            "TurnId(3) rejected"
        );
        assert_eq!(
            writer.write_interleaved_nonblocking(TurnId::new(2), &[0.5_f32; 16]),
            Err(PortError::Cancelled),
            "earlier TurnId(2) rejected"
        );
        assert_eq!(
            writer.write_interleaved_with_backpressure(
                TurnId::new(1),
                &[0.5_f32; 16],
                Duration::from_millis(5)
            ),
            Err(PortError::Cancelled),
            "backpressure write also rejects cancelled TurnId(1)"
        );

        // Out-of-order flush for TurnId(1) must not regress watermark below TurnId(3).
        let epoch_after_one = writer
            .flush_playback(TurnId::new(1))
            .expect("out-of-order flush bumps epoch");
        assert_eq!(epoch_after_one, 4, "epoch bumps to 4");
        assert_eq!(
            shared.cancelled_watermark(),
            Some(TurnId::new(3)),
            "watermark never regresses below 3"
        );
        assert_eq!(
            writer.write_interleaved_nonblocking(TurnId::new(2), &[0.5_f32; 16]),
            Err(PortError::Cancelled),
            "TurnId(2) remains cancelled"
        );

        // Newer TurnId(4) succeeds under epoch 4 and renders cleanly.
        writer
            .write_interleaved_nonblocking(TurnId::new(4), &[0.25_f32; 32])
            .expect("newer TurnId(4) succeeds");
        let mut out = [0.0_f32; 32];
        renderer.render_interleaved(&mut out);
        assert_eq!(renderer.observed_epoch(), 4, "renderer observes epoch 4");
        assert!(
            out.iter().all(|&s| (s - 0.25).abs() < 1e-6),
            "TurnId(4) samples render cleanly"
        );
    }

    #[test]
    fn dac_turn_id_and_sample_drain_counters_track_normal_and_flushed_playback() {
        let (mut writer, mut renderer, _ref_rx, shared) =
            playback_channel(16_000, 2, 1_000, 1_000, DEFAULT_FADE_MS, 0)
                .expect("playback channel constructs");

        assert_eq!(
            shared.last_rendered_turn_id(),
            None,
            "initial last_rendered_turn_id is None"
        );
        assert_eq!(shared.enqueued_samples(), 0, "no samples enqueued yet");
        assert_eq!(shared.consumed_samples(), 0, "no samples consumed yet");
        assert!(shared.is_playback_drained(), "empty ring is drained");

        // Underrun silence does not set last_rendered_turn_id.
        let mut silence = [0.0_f32; 20];
        renderer.render_interleaved(&mut silence);
        assert_eq!(
            shared.last_rendered_turn_id(),
            None,
            "underrun silence must not report a rendered turn"
        );

        // Enqueue 100 stereo samples (50 frames) for TurnId(1).
        let turn1 = TurnId::new(1);
        writer
            .write_interleaved_nonblocking(turn1, &[0.5_f32; 100])
            .expect("write turn 1 succeeds");
        assert_eq!(writer.enqueued_samples(), 100, "100 samples enqueued");
        assert!(!shared.is_playback_drained(), "queued samples not drained");

        // Render 40 samples (20 frames).
        let mut part1 = [0.0_f32; 40];
        renderer.render_interleaved(&mut part1);
        assert_eq!(
            writer.last_rendered_turn_id(),
            Some(turn1),
            "DAC reports TurnId(1) on first rendered frame"
        );
        assert_eq!(writer.consumed_samples(), 40, "40 samples consumed");
        assert!(!shared.is_playback_drained(), "60 samples still queued");

        // Render remaining 60 samples (30 frames) to drain completely.
        let mut part2 = [0.0_f32; 60];
        renderer.render_interleaved(&mut part2);
        assert_eq!(shared.consumed_samples(), 100, "all 100 samples consumed");
        assert!(shared.is_playback_drained(), "ring is fully drained");

        // Enqueue 200 samples for TurnId(2), render 20, then flush and verify stale drain updates consumed_samples
        // without reporting TurnId(2) beyond what already rendered, and TurnId(3) updates on render.
        let turn2 = TurnId::new(2);
        writer
            .write_interleaved_with_backpressure(turn2, &[0.3_f32; 200], Duration::from_millis(20))
            .expect("backpressure write turn 2 succeeds");
        assert_eq!(shared.enqueued_samples(), 300, "300 cumulative enqueued");

        let mut turn2_head = [0.0_f32; 20];
        renderer.render_interleaved(&mut turn2_head);
        assert_eq!(
            shared.last_rendered_turn_id(),
            Some(turn2),
            "DAC advances to TurnId(2)"
        );
        assert_eq!(shared.consumed_samples(), 120, "120 cumulative consumed");

        // Flush TurnId(2) while 180 samples remain queued, then render 100 frames (80 fade + 20 zero).
        let _: u64 = writer.flush_playback(turn2).expect("flush turn 2 succeeds");
        let mut fade_out = [0.0_f32; 200];
        renderer.render_interleaved(&mut fade_out);
        assert_eq!(
            shared.consumed_samples(),
            300,
            "drain_stale_samples accounts for all 180 flushed samples"
        );
        assert!(
            shared.is_playback_drained(),
            "drained after stale samples discarded"
        );

        // Enqueue TurnId(3), flush TurnId(3) before it ever renders, verify last_rendered_turn_id stays TurnId(2).
        let turn3 = TurnId::new(3);
        writer
            .write_interleaved_nonblocking(turn3, &[0.4_f32; 40])
            .expect("write turn 3 succeeds");
        let _: u64 = writer.flush_playback(turn3).expect("flush turn 3 succeeds");
        let mut after_t3_flush = [0.0_f32; 40];
        renderer.render_interleaved(&mut after_t3_flush);
        assert_eq!(
            shared.last_rendered_turn_id(),
            Some(turn2),
            "drained stale TurnId(3) samples must not update last_rendered_turn_id"
        );
        assert_eq!(shared.enqueued_samples(), 340, "340 cumulative enqueued");
        assert_eq!(shared.consumed_samples(), 340, "340 cumulative consumed");

        // Enqueue and render TurnId(4), verifying last_rendered_turn_id updates to TurnId(4).
        let turn4 = TurnId::new(4);
        writer
            .write_interleaved_nonblocking(turn4, &[0.2_f32; 20])
            .expect("write turn 4 succeeds");
        let mut t4_out = [0.0_f32; 20];
        renderer.render_interleaved(&mut t4_out);
        assert_eq!(
            shared.last_rendered_turn_id(),
            Some(turn4),
            "DAC updates to TurnId(4) on active render"
        );
        assert!(
            shared.is_playback_drained(),
            "TurnId(4) drained cleanly after render"
        );
    }

    #[test]
    fn smooth_gain_ducking_and_restoration_mirror_post_gain_aec_reference() {
        // 16 kHz stereo: 40 ms duck ramp = 640 frames.
        let (mut writer, mut renderer, mut ref_rx, shared) = playback_channel(
            16_000,
            2,
            4_000,
            4_000,
            DEFAULT_FADE_MS,
            DEFAULT_YIELD_FADE_MS,
        )
        .expect("playback channel constructs");
        assert!(!shared.is_playback_ducked(), "starts unducked");
        assert!(
            (renderer.current_gain() - 1.0_f32).abs() < 1e-6,
            "initial gain is 1.0"
        );

        let stereo: Vec<f32> = std::iter::repeat_n([0.8_f32, 0.4_f32], 1_600)
            .flatten()
            .collect();
        writer
            .write_interleaved_nonblocking(TurnId::new(1), &stereo)
            .expect("write stereo succeeds");

        // Warm 10 frames at full 1.0 gain -> mono = 0.6.
        let mut warm = vec![0.0_f32; 20];
        renderer.render_interleaved(&mut warm);
        assert!(
            warm.as_chunks::<2>()
                .0
                .iter()
                .all(|f| (f[0] - 0.8).abs() < 1e-6),
            "warm output at full gain"
        );
        drop(drain_ref(&mut ref_rx));

        // Duck -> slews linearly from 1.0 to 0.35 over 640 frames (40 ms).
        shared.set_playback_ducked(true);
        assert!(shared.is_playback_ducked(), "ducked flag active");
        let mut duck_out = vec![0.0_f32; 700 * 2];
        renderer.render_interleaved(&mut duck_out);
        let duck_ref = drain_ref(&mut ref_rx);
        assert_eq!(duck_ref.len(), 700, "all 700 ducked frames mirrored");
        for idx in 1..640_usize {
            assert!(
                duck_out[idx * 2] < duck_out[(idx - 1) * 2],
                "duck ramp decreases monotonically at frame {idx}"
            );
        }
        assert!(
            (renderer.current_gain() - DEFAULT_DUCK_GAIN).abs() < 1e-4,
            "gain settles at DEFAULT_DUCK_GAIN"
        );
        assert!(
            (duck_out[699 * 2] - 0.8_f32 * DEFAULT_DUCK_GAIN).abs() < 1e-4,
            "steady ducked left channel equals 0.8 * 0.35"
        );
        for (idx, &r) in duck_ref.iter().enumerate() {
            let expected_mono = f32::midpoint(duck_out[idx * 2], duck_out[idx * 2 + 1]);
            assert!(
                (r - expected_mono).abs() < 1e-6,
                "AEC ref at duck frame {idx} matches post-gain mono"
            );
        }

        // Restore -> slews linearly from 0.35 back to 1.0 over 640 frames (40 ms).
        shared.set_playback_ducked(false);
        let mut restore_out = vec![0.0_f32; 700 * 2];
        renderer.render_interleaved(&mut restore_out);
        let restore_ref = drain_ref(&mut ref_rx);
        assert_eq!(restore_ref.len(), 700, "all 700 restored frames mirrored");
        for idx in 1..640_usize {
            assert!(
                restore_out[idx * 2] > restore_out[(idx - 1) * 2],
                "restore ramp increases monotonically at frame {idx}"
            );
        }
        assert!(
            (renderer.current_gain() - 1.0_f32).abs() < 1e-4,
            "gain settles back at 1.0"
        );
        assert!(
            (restore_out[699 * 2] - 0.8_f32).abs() < 1e-4,
            "steady restored left channel returns to 0.8"
        );
        for (idx, &r) in restore_ref.iter().enumerate() {
            let expected_mono = f32::midpoint(restore_out[idx * 2], restore_out[idx * 2 + 1]);
            assert!(
                (r - expected_mono).abs() < 1e-6,
                "AEC ref at restore frame {idx} matches post-gain mono"
            );
        }
    }

    #[test]
    fn yield_fade_plays_stale_audio_from_latched_gain_without_swell_and_mirrors_aec() {
        // 16 kHz mono: 160 ms yield fade = 2560 frames.
        let (mut writer, mut renderer, mut ref_rx, shared) = playback_channel(
            16_000,
            1,
            6_000,
            6_000,
            DEFAULT_FADE_MS,
            DEFAULT_YIELD_FADE_MS,
        )
        .expect("playback channel constructs");
        assert_eq!(
            renderer.yield_fade_total_frames(),
            2_560,
            "160 ms at 16 kHz is 2560 frames"
        );

        let turn1 = TurnId::new(1);
        writer
            .write_interleaved_nonblocking(turn1, &[0.8_f32; 1_000])
            .expect("enqueue turn 1");

        // Duck fully to 0.35 first so we verify no gain swell occurs on flush_turn.
        shared.set_playback_ducked(true);
        let mut warm = vec![0.0_f32; 700];
        renderer.render_interleaved(&mut warm);
        assert!(
            (renderer.current_gain() - DEFAULT_DUCK_GAIN).abs() < 1e-4,
            "turn 1 is settled at ducked gain"
        );
        assert_eq!(
            shared.last_rendered_turn_id(),
            Some(turn1),
            "DAC reports Turn 1"
        );
        drop(drain_ref(&mut ref_rx));

        // Queue epoch-1 Turn 2 samples that will become stale when flushed before ever rendering.
        let turn2 = TurnId::new(2);
        writer
            .write_interleaved_nonblocking(turn2, &[0.8_f32; 3_000])
            .expect("enqueue turn 2");

        // Flush clears ducking flag after epoch bump and queues Turn 3 in epoch 2.
        let new_epoch = writer.flush_playback(turn2).expect("flush turn 2");
        assert_eq!(new_epoch, 2, "epoch bumped to 2");
        assert!(!shared.is_playback_ducked(), "flush clears ducking flag");

        let turn3 = TurnId::new(3);
        writer
            .write_interleaved_nonblocking(turn3, &[-0.5_f32; 100])
            .expect("enqueue turn 3");

        // Render 2560 samples (160 ms yield fade): plays stale Turn 1 + Turn 2 from 0.28 to 0.0,
        // drains remaining stale Turn 2 samples, and does NOT update last_rendered_turn_id to Turn 2.
        let mut fade_out = vec![0.0_f32; 2_560];
        renderer.render_interleaved(&mut fade_out);

        assert!(
            fade_out[0] <= 0.8_f32 * DEFAULT_DUCK_GAIN + 1e-4 && fade_out[0] > 0.27_f32,
            "yield fade latches ducked gain without swelling toward 1.0 (got {})",
            fade_out[0]
        );
        for idx in 1..2_560_usize {
            assert!(
                fade_out[idx] < fade_out[idx - 1],
                "yield fade strictly decreases at frame {idx}"
            );
        }
        assert!(
            fade_out[2_559].abs() < 1e-6,
            "yield fade reaches 0.0 at 160 ms"
        );
        assert_eq!(
            shared.last_rendered_turn_id(),
            Some(turn1),
            "stale yield-faded Turn 2 samples must not update last_rendered_turn_id"
        );
        assert_eq!(
            shared.consumed_samples(),
            4_000,
            "all 4000 stale samples (played + drained) consumed after yield fade"
        );

        // Render next 100 samples: Turn 3 plays immediately at full 1.0 gain (-0.5).
        let mut turn3_out = vec![0.0_f32; 100];
        renderer.render_interleaved(&mut turn3_out);
        assert!(
            turn3_out.iter().all(|&s| (s + 0.5).abs() < 1e-6),
            "Turn 3 resumes immediately at full 1.0 gain after yield fade"
        );
        assert_eq!(
            shared.consumed_samples(),
            4_100,
            "all 4000 stale samples plus 100 Turn 3 samples consumed"
        );
        assert_eq!(
            shared.last_rendered_turn_id(),
            Some(turn3),
            "last_rendered_turn_id advances to Turn 3 only when Turn 3 renders"
        );
        let mirrored = drain_ref(&mut ref_rx);
        assert_eq!(mirrored.len(), 2_660, "all 2660 rendered frames mirrored");
        for (idx, (&s, &r)) in fade_out
            .iter()
            .chain(turn3_out.iter())
            .zip(mirrored.iter())
            .enumerate()
        {
            assert!(
                (s - r).abs() < 1e-6,
                "AEC reference at idx {idx} matches rendered post-fade sample"
            );
        }
    }

    #[test]
    fn yield_fade_falls_back_to_declick_on_early_stale_exhaustion_and_inactive_flush() {
        // 16 kHz mono: 160 ms yield fade = 2560 frames, 5 ms de-click = 80 frames.
        let (mut writer, mut renderer, mut ref_rx, shared) = playback_channel(
            16_000,
            1,
            2_000,
            2_000,
            DEFAULT_FADE_MS,
            DEFAULT_YIELD_FADE_MS,
        )
        .expect("playback channel constructs");

        // Enqueue only 200 samples of Turn 1: render 100, flush, remaining 100 run dry early.
        let turn1 = TurnId::new(1);
        writer
            .write_interleaved_nonblocking(turn1, &[0.8_f32; 200])
            .expect("enqueue turn 1");
        let mut warm = [0.0_f32; 100];
        renderer.render_interleaved(&mut warm);
        drop(drain_ref(&mut ref_rx));

        let _: u64 = writer.flush_playback(turn1).expect("flush turn 1");
        let mut out = [0.0_f32; 220];
        renderer.render_interleaved(&mut out);

        // First 100 samples play stale audio under yield fade (gain drops slightly from 1.0).
        assert!(
            (out[0] - 0.8_f32 * (2_559.0 / 2_560.0)).abs() < 1e-5,
            "first stale sample uses yield fade gain"
        );
        // Sample 99 is the last non-zero stale sample; samples 100..180 run the 80-frame de-click ramp.
        assert!(
            out[100] > 0.7 && out[100] < out[99],
            "de-click ramp picks up seamlessly from last post-yield-fade sample"
        );
        assert!(
            out[179].abs() < 1e-6,
            "de-click ramp reaches 0.0 at 80 frames"
        );
        assert!(
            out[180..].iter().all(|&s| s == 0.0_f32),
            "post-declick silence is exact 0.0"
        );
        let mirrored = drain_ref(&mut ref_rx);
        assert_eq!(mirrored, out, "AEC ref mirrors exact yield+declick samples");

        // Inactive flush: enqueue Turn 2, duck without rendering Turn 2, flush Turn 2 before it renders.
        let turn2 = TurnId::new(2);
        writer
            .write_interleaved_nonblocking(turn2, &[0.6_f32; 64])
            .expect("enqueue turn 2");
        shared.set_playback_ducked(true);
        let _: u64 = writer.flush_playback(turn2).expect("inactive flush turn 2");
        assert!(
            !shared.is_playback_ducked(),
            "inactive flush clears ducking"
        );

        let mut silent = [9.0_f32; 64];
        renderer.render_interleaved(&mut silent);
        assert!(
            silent.iter().all(|&s| s == 0.0_f32),
            "inactive flush drains stale Turn 2 immediately and renders silence"
        );
        assert_eq!(
            shared.last_rendered_turn_id(),
            Some(turn1),
            "stale Turn 2 never updated last_rendered_turn_id"
        );
        assert!(
            (renderer.current_gain() - 1.0_f32).abs() < 1e-6,
            "gain reset to 1.0 after inactive flush"
        );
    }
}
