//! Thin `cpal` hardware leaf implementing `DuplexAudio` over lock-free `rtrb` rings.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, Error, ErrorKind, FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use voice_core::TurnId;
use voice_core::ports::{AudioChunk, DuplexAudio, PortError};

use super::DuplexAudioConfig;
use super::pipeline::{
    CaptureWriter, DuplexCapture, DuplexPipeline, DuplexPipelineParts, DuplexPlayback,
    DuplexStreamFormat,
};
use super::playback::{PlaybackRenderer, PlaybackShared};

const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_millis(500);

/// Sample formats supported by [`CpalDuplexAudio`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupportedSampleFormat {
    /// 32-bit floating-point PCM in `[-1.0, 1.0]`.
    F32,
    /// Signed 16-bit integer PCM.
    I16,
    /// Unsigned 16-bit integer PCM.
    U16,
    /// Signed 32-bit integer PCM.
    I32,
}

impl TryFrom<SampleFormat> for SupportedSampleFormat {
    type Error = PortError;

    fn try_from(format: SampleFormat) -> Result<Self, Self::Error> {
        match format {
            SampleFormat::F32 => Ok(Self::F32),
            SampleFormat::I16 => Ok(Self::I16),
            SampleFormat::U16 => Ok(Self::U16),
            SampleFormat::I32 => Ok(Self::I32),
            other @ (SampleFormat::I8
            | SampleFormat::I24
            | SampleFormat::I64
            | SampleFormat::U8
            | SampleFormat::U24
            | SampleFormat::U32
            | SampleFormat::U64
            | SampleFormat::F64
            | SampleFormat::DsdU8
            | SampleFormat::DsdU16
            | SampleFormat::DsdU32
            | _) => Err(PortError::Failed(format!(
                "unsupported cpal sample format: {other}"
            ))),
        }
    }
}

/// Clamps finite PCM samples to `[-1.0, 1.0]` and replaces non-finite inputs with `0.0`.
#[must_use]
pub fn sanitize_unit_sample(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-1.0_f32, 1.0_f32)
    } else {
        0.0_f32
    }
}

/// Converts a hardware sample of type `T` to sanitized normalized `f32` in `[-1.0, 1.0]`.
#[must_use]
pub fn f32_from_sample<T>(sample: T) -> f32
where
    f32: FromSample<T>,
{
    sanitize_unit_sample(f32::from_sample_(sample))
}

/// Converts a normalized `f32` sample into target hardware sample type `T` safely.
#[must_use]
pub fn sample_from_f32<T>(sample: f32) -> T
where
    T: FromSample<f32>,
{
    T::from_sample_(sanitize_unit_sample(sample))
}

/// Maps a [`cpal::Error`] into [`PortError::Unavailable`] or [`PortError::Failed`].
#[must_use]
pub fn map_cpal_error(context: &str, err: &Error) -> PortError {
    match err.kind() {
        ErrorKind::DeviceNotAvailable
        | ErrorKind::HostUnavailable
        | ErrorKind::DeviceBusy
        | ErrorKind::PermissionDenied
        | ErrorKind::UnsupportedOperation => PortError::Unavailable(format!("{context}: {err}")),
        ErrorKind::UnsupportedConfig
        | ErrorKind::StreamInvalidated
        | ErrorKind::InvalidInput
        | ErrorKind::ResourceExhausted
        | ErrorKind::BackendError
        | ErrorKind::DeviceChanged
        | ErrorKind::RealtimeDenied
        | ErrorKind::Xrun
        | ErrorKind::Other
        | _ => PortError::Failed(format!("{context}: {err}")),
    }
}

const ERR_NONE: u8 = 0;
const ERR_DEVICE_NOT_AVAILABLE: u8 = 1;
const ERR_HOST_UNAVAILABLE: u8 = 2;
const ERR_DEVICE_BUSY: u8 = 3;
const ERR_PERMISSION_DENIED: u8 = 4;
const ERR_UNSUPPORTED_OP: u8 = 5;
const ERR_UNSUPPORTED_CONFIG: u8 = 6;
const ERR_STREAM_INVALIDATED: u8 = 7;
const ERR_INVALID_INPUT: u8 = 8;
const ERR_RESOURCE_EXHAUSTED: u8 = 9;
const ERR_BACKEND_ERROR: u8 = 10;
const ERR_OTHER: u8 = 11;

fn encode_fatal_error(kind: ErrorKind) -> Option<u8> {
    match kind {
        ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged => None,
        ErrorKind::DeviceNotAvailable => Some(ERR_DEVICE_NOT_AVAILABLE),
        ErrorKind::HostUnavailable => Some(ERR_HOST_UNAVAILABLE),
        ErrorKind::DeviceBusy => Some(ERR_DEVICE_BUSY),
        ErrorKind::PermissionDenied => Some(ERR_PERMISSION_DENIED),
        ErrorKind::UnsupportedOperation => Some(ERR_UNSUPPORTED_OP),
        ErrorKind::UnsupportedConfig => Some(ERR_UNSUPPORTED_CONFIG),
        ErrorKind::StreamInvalidated => Some(ERR_STREAM_INVALIDATED),
        ErrorKind::InvalidInput => Some(ERR_INVALID_INPUT),
        ErrorKind::ResourceExhausted => Some(ERR_RESOURCE_EXHAUSTED),
        ErrorKind::BackendError => Some(ERR_BACKEND_ERROR),
        ErrorKind::Other | _ => Some(ERR_OTHER),
    }
}

/// Lock-free, allocation-free error latch shared with `cpal` stream error callbacks.
#[derive(Debug, Default)]
pub struct StreamErrorLatch {
    fatal_code: AtomicU8,
    transient_warnings: AtomicU64,
}

impl StreamErrorLatch {
    /// Creates an empty error latch.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            fatal_code: AtomicU8::new(ERR_NONE),
            transient_warnings: AtomicU64::new(0),
        }
    }

    /// Records a `cpal` callback error without allocating or blocking.
    pub fn record(&self, err: &Error) {
        if let Some(code) = encode_fatal_error(err.kind()) {
            match self.fatal_code.compare_exchange(
                ERR_NONE,
                code,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) | Err(_) => {}
            }
        } else {
            let _: u64 = self.transient_warnings.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Returns the number of non-fatal transient warnings (`Xrun`, `RealtimeDenied`, `DeviceChanged`).
    #[must_use]
    pub fn transient_warnings(&self) -> u64 {
        self.transient_warnings.load(Ordering::Relaxed)
    }

    /// Returns `Err(PortError)` if a fatal stream error has been latched.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Unavailable`] or [`PortError::Failed`] corresponding to the latched error.
    pub fn check(&self) -> Result<(), PortError> {
        match self.fatal_code.load(Ordering::Acquire) {
            ERR_NONE => Ok(()),
            ERR_DEVICE_NOT_AVAILABLE => Err(PortError::Unavailable(
                "cpal audio stream device unavailable".to_owned(),
            )),
            ERR_HOST_UNAVAILABLE => Err(PortError::Unavailable(
                "cpal audio host unavailable".to_owned(),
            )),
            ERR_DEVICE_BUSY => Err(PortError::Unavailable("cpal audio device busy".to_owned())),
            ERR_PERMISSION_DENIED => Err(PortError::Unavailable(
                "cpal audio device permission denied".to_owned(),
            )),
            ERR_UNSUPPORTED_OP => Err(PortError::Unavailable(
                "cpal audio operation unsupported".to_owned(),
            )),
            ERR_UNSUPPORTED_CONFIG => Err(PortError::Failed(
                "cpal audio stream configuration unsupported".to_owned(),
            )),
            ERR_STREAM_INVALIDATED => Err(PortError::Failed(
                "cpal audio stream invalidated".to_owned(),
            )),
            ERR_INVALID_INPUT => Err(PortError::Failed(
                "cpal audio stream invalid input".to_owned(),
            )),
            ERR_RESOURCE_EXHAUSTED => Err(PortError::Failed(
                "cpal audio stream OS resources exhausted".to_owned(),
            )),
            ERR_BACKEND_ERROR => Err(PortError::Failed("cpal audio backend error".to_owned())),
            _ => Err(PortError::Failed("cpal audio stream failed".to_owned())),
        }
    }
}

fn build_typed_input_stream<T>(
    device: &Device,
    config: StreamConfig,
    mut writer: CaptureWriter,
    errors: Arc<StreamErrorLatch>,
) -> Result<Stream, PortError>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    device
        .build_input_stream::<T, _, _>(
            config,
            move |data, _info| writer.push_samples(data, f32_from_sample),
            move |err| errors.record(&err),
            None,
        )
        .map_err(|err| map_cpal_error("failed to build cpal input stream", &err))
}

fn build_typed_output_stream<T>(
    device: &Device,
    config: StreamConfig,
    mut renderer: PlaybackRenderer,
    errors: Arc<StreamErrorLatch>,
) -> Result<Stream, PortError>
where
    T: SizedSample + FromSample<f32>,
{
    device
        .build_output_stream::<T, _, _>(
            config,
            move |data, _info| renderer.render_into(data, sample_from_f32),
            move |err| errors.record(&err),
            None,
        )
        .map_err(|err| map_cpal_error("failed to build cpal output stream", &err))
}

/// Lock-free capture and flush half produced by [`CpalDuplexAudio::split`].
pub struct CpalCapture {
    #[expect(
        dead_code,
        reason = "keeps the cpal input stream alive until CpalCapture is dropped"
    )]
    input_stream: Stream,
    capture: DuplexCapture,
    stream_errors: Arc<StreamErrorLatch>,
}

impl fmt::Debug for CpalCapture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CpalCapture")
            .field("capture", &self.capture)
            .field("stream_errors", &self.stream_errors)
            .field("has_input_stream", &true)
            .finish_non_exhaustive()
    }
}

impl CpalCapture {
    /// Returns the echo-cancelled capture stream sample rate in hertz (`16_000` Hz).
    #[must_use]
    pub const fn capture_sample_rate_hz(&self) -> u32 {
        self.capture.capture_sample_rate_hz()
    }

    /// Pops the next available echo-cancelled 16 kHz mono capture chunk, or `None` if unavailable.
    ///
    /// # Errors
    ///
    /// Returns [`PortError`] if a `cpal` stream error latched or capture reading fails.
    pub fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError> {
        self.stream_errors.check()?;
        self.capture.read_capture()
    }

    /// Lock-free fence and epoch bump immediately flushing any queued playback for `turn_id`.
    ///
    /// # Errors
    ///
    /// Returns [`PortError`] if epoch overflow occurs or a `cpal` stream error latched.
    pub fn flush_playback(&self, turn_id: TurnId) -> Result<(), PortError> {
        self.capture.flush_playback(turn_id)?;
        self.stream_errors.check()
    }

    /// Sets whether active playback should smoothly duck toward [`crate::audio::DEFAULT_DUCK_GAIN`].
    pub fn set_playback_ducked(&self, ducked: bool) {
        self.capture.set_playback_ducked(ducked);
    }

    /// Returns `true` when playback ducking is currently requested.
    #[must_use]
    pub fn is_playback_ducked(&self) -> bool {
        self.capture.is_playback_ducked()
    }

    /// Returns a shared handle to lock-free playback DAC and drain counters.
    #[must_use]
    pub fn playback_shared(&self) -> Arc<PlaybackShared> {
        self.capture.playback_shared()
    }

    /// Returns the most recent non-zero [`TurnId`] rendered at the DAC, if any.
    #[must_use]
    pub fn last_rendered_turn_id(&self) -> Option<TurnId> {
        self.capture.last_rendered_turn_id()
    }

    /// Returns the cumulative number of interleaved samples pushed into the speaker ring.
    #[must_use]
    pub fn enqueued_samples(&self) -> u64 {
        self.capture.enqueued_samples()
    }

    /// Returns the cumulative number of interleaved samples popped or drained from the speaker ring.
    #[must_use]
    pub fn consumed_samples(&self) -> u64 {
        self.capture.consumed_samples()
    }

    /// Returns transient stream warning count observed by `cpal` error callbacks.
    #[must_use]
    pub fn transient_warnings(&self) -> u64 {
        self.stream_errors.transient_warnings()
    }

    /// Returns the number of capture frames dropped due to capture ring overflow.
    #[must_use]
    pub fn capture_dropped_frames(&self) -> u64 {
        self.capture.capture_dropped_frames()
    }

    /// Returns the number of render-reference frames dropped due to reference ring overflow.
    #[must_use]
    pub fn reference_dropped_frames(&self) -> u64 {
        self.capture.reference_dropped_frames()
    }
}

/// Playback feeder half produced by [`CpalDuplexAudio::split`].
pub struct CpalPlayback {
    #[expect(
        dead_code,
        reason = "keeps the cpal output stream alive until CpalPlayback is dropped"
    )]
    output_stream: Stream,
    playback: DuplexPlayback,
    stream_errors: Arc<StreamErrorLatch>,
    write_timeout: Duration,
}

impl fmt::Debug for CpalPlayback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CpalPlayback")
            .field("playback", &self.playback)
            .field("stream_errors", &self.stream_errors)
            .field("write_timeout", &self.write_timeout)
            .field("has_output_stream", &true)
            .finish_non_exhaustive()
    }
}

impl CpalPlayback {
    /// Returns the playback stream sample rate in hertz.
    #[must_use]
    pub const fn playback_sample_rate_hz(&self) -> u32 {
        self.playback.playback_sample_rate_hz()
    }

    /// Returns the number of interleaved output channels.
    #[must_use]
    pub const fn playback_channels(&self) -> u16 {
        self.playback.playback_channels()
    }

    /// Queues a synthesized playback audio chunk for `turn_id` using the configured backpressure timeout.
    ///
    /// # Errors
    ///
    /// Returns [`PortError`] if a stream error latched, the turn was cancelled, or playback writing fails.
    pub fn write_playback(&mut self, turn_id: TurnId, chunk: &AudioChunk) -> Result<(), PortError> {
        self.stream_errors.check()?;
        self.playback
            .write_playback_with_backpressure(turn_id, chunk, self.write_timeout)
    }

    /// Queues playback audio for `turn_id`, waiting up to `max_wait` for ring space while
    /// aborting immediately on barge-in cancellation.
    ///
    /// # Errors
    ///
    /// Returns [`PortError`] if a stream error latched, the turn was cancelled, or playback writing fails.
    pub fn write_playback_with_backpressure(
        &mut self,
        turn_id: TurnId,
        chunk: &AudioChunk,
        max_wait: Duration,
    ) -> Result<(), PortError> {
        self.stream_errors.check()?;
        self.playback
            .write_playback_with_backpressure(turn_id, chunk, max_wait)
    }

    /// Fences `turn_id`, bumps the playback epoch, and resets the playback resampler.
    ///
    /// # Errors
    ///
    /// Returns [`PortError`] if epoch overflow occurs or a stream error latched.
    pub fn flush_playback(&mut self, turn_id: TurnId) -> Result<(), PortError> {
        self.playback.flush_playback(turn_id)?;
        self.stream_errors.check()
    }

    /// Returns a shared handle to lock-free playback DAC and drain counters.
    #[must_use]
    pub fn playback_shared(&self) -> Arc<PlaybackShared> {
        self.playback.playback_shared()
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

    /// Returns transient stream warning count observed by `cpal` error callbacks.
    #[must_use]
    pub fn transient_warnings(&self) -> u64 {
        self.stream_errors.transient_warnings()
    }
}

/// Full-duplex [`DuplexAudio`] adapter backed by `cpal` streams and [`DuplexPipeline`].
pub struct CpalDuplexAudio {
    input_stream: Stream,
    output_stream: Stream,
    pipeline: DuplexPipeline,
    stream_errors: Arc<StreamErrorLatch>,
    write_timeout: Duration,
}

impl fmt::Debug for CpalDuplexAudio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CpalDuplexAudio")
            .field("pipeline", &self.pipeline)
            .field("stream_errors", &self.stream_errors)
            .field("write_timeout", &self.write_timeout)
            .finish_non_exhaustive()
    }
}

impl CpalDuplexAudio {
    /// Opens full-duplex audio on the host's default input and output devices.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Unavailable`] if no default input or output device exists or
    /// permission is denied, or [`PortError::Failed`] if device negotiation or stream setup fails.
    pub fn open_default(config: DuplexAudioConfig) -> Result<Self, PortError> {
        let host = cpal::default_host();
        let input_device = host.default_input_device().ok_or_else(|| {
            PortError::Unavailable("no default cpal input device available".to_owned())
        })?;
        let output_device = host.default_output_device().ok_or_else(|| {
            PortError::Unavailable("no default cpal output device available".to_owned())
        })?;
        Self::open_devices(&input_device, &output_device, config)
    }

    /// Opens full-duplex audio on explicit `input_device` and `output_device` handles.
    ///
    /// # Errors
    ///
    /// Returns [`PortError`] if negotiating defaults, validating sample formats, building streams,
    /// or starting playback fails.
    pub fn open_devices(
        input_device: &Device,
        output_device: &Device,
        config: DuplexAudioConfig,
    ) -> Result<Self, PortError> {
        let input_supported = input_device
            .default_input_config()
            .map_err(|err| map_cpal_error("failed to query default input config", &err))?;
        let output_supported = output_device
            .default_output_config()
            .map_err(|err| map_cpal_error("failed to query default output config", &err))?;

        let input_format = SupportedSampleFormat::try_from(input_supported.sample_format())?;
        let output_format = SupportedSampleFormat::try_from(output_supported.sample_format())?;

        let stream_format = DuplexStreamFormat {
            capture_sample_rate_hz: input_supported.sample_rate(),
            capture_channels: input_supported.channels(),
            playback_sample_rate_hz: output_supported.sample_rate(),
            playback_channels: output_supported.channels(),
        };

        let DuplexPipelineParts {
            pipeline,
            capture_writer,
            playback_renderer,
        } = DuplexPipeline::create(stream_format, config)?;

        let stream_errors = Arc::new(StreamErrorLatch::new());

        let input_stream = match input_format {
            SupportedSampleFormat::F32 => build_typed_input_stream::<f32>(
                input_device,
                input_supported.config(),
                capture_writer,
                Arc::clone(&stream_errors),
            )?,
            SupportedSampleFormat::I16 => build_typed_input_stream::<i16>(
                input_device,
                input_supported.config(),
                capture_writer,
                Arc::clone(&stream_errors),
            )?,
            SupportedSampleFormat::U16 => build_typed_input_stream::<u16>(
                input_device,
                input_supported.config(),
                capture_writer,
                Arc::clone(&stream_errors),
            )?,
            SupportedSampleFormat::I32 => build_typed_input_stream::<i32>(
                input_device,
                input_supported.config(),
                capture_writer,
                Arc::clone(&stream_errors),
            )?,
        };

        let output_stream = match output_format {
            SupportedSampleFormat::F32 => build_typed_output_stream::<f32>(
                output_device,
                output_supported.config(),
                playback_renderer,
                Arc::clone(&stream_errors),
            )?,
            SupportedSampleFormat::I16 => build_typed_output_stream::<i16>(
                output_device,
                output_supported.config(),
                playback_renderer,
                Arc::clone(&stream_errors),
            )?,
            SupportedSampleFormat::U16 => build_typed_output_stream::<u16>(
                output_device,
                output_supported.config(),
                playback_renderer,
                Arc::clone(&stream_errors),
            )?,
            SupportedSampleFormat::I32 => build_typed_output_stream::<i32>(
                output_device,
                output_supported.config(),
                playback_renderer,
                Arc::clone(&stream_errors),
            )?,
        };

        input_stream
            .play()
            .map_err(|err| map_cpal_error("failed to start cpal input stream", &err))?;
        output_stream
            .play()
            .map_err(|err| map_cpal_error("failed to start cpal output stream", &err))?;

        Ok(Self {
            input_stream,
            output_stream,
            pipeline,
            stream_errors,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
        })
    }

    /// Splits this adapter into independent [`CpalCapture`] and [`CpalPlayback`] halves so
    /// capture/flush never contends with playback backpressure.
    #[must_use]
    pub fn split(self) -> (CpalCapture, CpalPlayback) {
        let (capture, playback) = self.pipeline.split();
        let capture_half = CpalCapture {
            input_stream: self.input_stream,
            capture,
            stream_errors: Arc::clone(&self.stream_errors),
        };
        let playback_half = CpalPlayback {
            output_stream: self.output_stream,
            playback,
            stream_errors: self.stream_errors,
            write_timeout: self.write_timeout,
        };
        (capture_half, playback_half)
    }

    /// Returns transient stream warning count observed by `cpal` error callbacks.
    #[must_use]
    pub fn transient_warnings(&self) -> u64 {
        self.stream_errors.transient_warnings()
    }

    /// Returns the number of capture frames dropped due to capture ring overflow.
    #[must_use]
    pub fn capture_dropped_frames(&self) -> u64 {
        self.pipeline.capture_dropped_frames()
    }

    /// Returns the number of render-reference frames dropped due to reference ring overflow.
    #[must_use]
    pub fn reference_dropped_frames(&self) -> u64 {
        self.pipeline.reference_dropped_frames()
    }
}

impl DuplexAudio for CpalDuplexAudio {
    fn capture_sample_rate_hz(&self) -> u32 {
        self.pipeline.capture_sample_rate_hz()
    }

    fn playback_sample_rate_hz(&self) -> u32 {
        self.pipeline.playback_sample_rate_hz()
    }

    fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError> {
        self.stream_errors.check()?;
        self.pipeline.read_capture()
    }

    fn write_playback(&mut self, turn_id: TurnId, chunk: &AudioChunk) -> Result<(), PortError> {
        self.stream_errors.check()?;
        self.pipeline
            .write_playback_with_backpressure(turn_id, chunk, self.write_timeout)
    }

    fn flush_playback(&mut self, turn_id: TurnId) -> Result<(), PortError> {
        self.pipeline.flush_playback(turn_id)?;
        self.stream_errors.check()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_format_validation_accepts_supported_and_rejects_unsupported() {
        assert_eq!(
            SupportedSampleFormat::try_from(SampleFormat::F32),
            Ok(SupportedSampleFormat::F32),
            "F32 is supported"
        );
        assert_eq!(
            SupportedSampleFormat::try_from(SampleFormat::I16),
            Ok(SupportedSampleFormat::I16),
            "I16 is supported"
        );
        assert_eq!(
            SupportedSampleFormat::try_from(SampleFormat::U16),
            Ok(SupportedSampleFormat::U16),
            "U16 is supported"
        );
        assert_eq!(
            SupportedSampleFormat::try_from(SampleFormat::I32),
            Ok(SupportedSampleFormat::I32),
            "I32 is supported"
        );

        for unsupported in [SampleFormat::F64, SampleFormat::I8, SampleFormat::U8] {
            assert!(
                matches!(
                    SupportedSampleFormat::try_from(unsupported),
                    Err(PortError::Failed(_))
                ),
                "format {unsupported} must be rejected"
            );
        }
    }

    #[test]
    fn callback_sample_conversions_handle_all_formats_and_extremes() {
        let probes = [
            -1.0_f32,
            -0.5,
            0.0,
            0.5,
            1.0,
            2.0,
            -2.0,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
        ];

        // f32 -> T -> f32 must never panic or overflow even on extreme/non-finite inputs.
        for &raw in &probes {
            let expected = sanitize_unit_sample(raw);

            {
                let converted: f32 = sample_from_f32(raw);
                assert!(
                    (f32_from_sample(converted) - expected).abs() < 1e-6,
                    "f32 round-trip for {raw}"
                );
            }
            {
                let converted: i16 = sample_from_f32(raw);
                assert!(
                    (f32_from_sample(converted) - expected).abs() < 1e-3,
                    "i16 round-trip for {raw}"
                );
            }
            {
                let converted: u16 = sample_from_f32(raw);
                assert!(
                    (f32_from_sample(converted) - expected).abs() < 1e-3,
                    "u16 round-trip for {raw}"
                );
            }
            {
                let converted: i32 = sample_from_f32(raw);
                assert!(
                    (f32_from_sample(converted) - expected).abs() < 1e-5,
                    "i32 round-trip for {raw}"
                );
            }
        }
    }

    #[test]
    fn i16_ring_capture_and_playback_render_preserve_waveform() {
        // Verify direct CaptureWriter::push_samples and PlaybackRenderer::render_into with i16.
        // Use an AC 1 kHz tone for capture so AEC3's DC high-pass filter preserves the waveform,
        // and also verify exact DC conversion directly via CaptureWriter.
        let (cap_tx, mut cap_rx) = rtrb::RingBuffer::new(16);
        let mut direct_writer = CaptureWriter::new(cap_tx, 1, Arc::new(AtomicU64::new(0)));
        direct_writer.push_samples(&[16_384_i16, -16_384_i16], f32_from_sample);
        assert!(
            (cap_rx.pop().expect("first sample") - 0.5).abs() < 1e-3,
            "CaptureWriter converts +16384 i16 to 0.5 f32"
        );
        assert!(
            (cap_rx.pop().expect("second sample") + 0.5).abs() < 1e-3,
            "CaptureWriter converts -16384 i16 to -0.5 f32"
        );

        let parts = DuplexPipeline::create(
            DuplexStreamFormat {
                capture_sample_rate_hz: 16_000,
                capture_channels: 1,
                playback_sample_rate_hz: 16_000,
                playback_channels: 1,
            },
            DuplexAudioConfig::default(),
        )
        .expect("pipeline constructs");
        let mut pipeline = parts.pipeline;
        let mut capture_writer = parts.capture_writer;
        let mut playback_renderer = parts.playback_renderer;

        let i16_in: Vec<i16> = (0..160_u16)
            .map(|idx| {
                let phase = core::f32::consts::TAU * 1_000.0 * f32::from(idx) / 16_000.0;
                sample_from_f32(0.5 * phase.sin())
            })
            .collect();
        capture_writer.push_samples(&i16_in, f32_from_sample);
        let chunk = pipeline
            .read_capture()
            .expect("capture read succeeds")
            .expect("10 ms i16 chunk emitted");
        let peak = chunk
            .pcm
            .iter()
            .copied()
            .map(f32::abs)
            .fold(0.0_f32, f32::max);
        assert!(
            peak > 0.25,
            "1 kHz i16 capture tone preserves signal through pipeline (peak={peak})"
        );

        pipeline
            .write_playback(
                TurnId::new(1),
                &AudioChunk {
                    pcm: vec![0.5_f32; 160],
                    sample_rate_hz: 16_000,
                },
            )
            .expect("playback write succeeds");
        let mut i16_out = [0_i16; 160];
        playback_renderer.render_into(&mut i16_out, sample_from_f32);
        assert!(
            i16_out.iter().all(|&s| (i32::from(s) - 16_384).abs() <= 2),
            "i16 output renders near 16384"
        );
    }

    #[test]
    fn cpal_error_mapping_and_stream_error_latch_behave_as_specified() {
        assert!(
            matches!(
                map_cpal_error("open", &Error::new(ErrorKind::DeviceNotAvailable)),
                PortError::Unavailable(_)
            ),
            "DeviceNotAvailable maps to Unavailable"
        );
        assert!(
            matches!(
                map_cpal_error("open", &Error::new(ErrorKind::PermissionDenied)),
                PortError::Unavailable(_)
            ),
            "PermissionDenied maps to Unavailable"
        );
        assert!(
            matches!(
                map_cpal_error("build", &Error::new(ErrorKind::UnsupportedConfig)),
                PortError::Failed(_)
            ),
            "UnsupportedConfig maps to Failed"
        );

        let latch = StreamErrorLatch::new();
        assert_eq!(latch.check(), Ok(()), "new latch is healthy");

        // Transient warnings do not trip fatal check.
        latch.record(&Error::new(ErrorKind::Xrun));
        latch.record(&Error::new(ErrorKind::RealtimeDenied));
        latch.record(&Error::new(ErrorKind::DeviceChanged));
        assert_eq!(latch.transient_warnings(), 3, "transient warnings counted");
        assert_eq!(latch.check(), Ok(()), "transient warnings do not fail");

        // First fatal error wins and maps cleanly.
        latch.record(&Error::new(ErrorKind::DeviceNotAvailable));
        latch.record(&Error::new(ErrorKind::BackendError));
        assert!(
            matches!(latch.check(), Err(PortError::Unavailable(_))),
            "first fatal Unavailable error remains latched"
        );

        let failed_latch = StreamErrorLatch::new();
        failed_latch.record(&Error::new(ErrorKind::StreamInvalidated));
        assert!(
            matches!(failed_latch.check(), Err(PortError::Failed(_))),
            "StreamInvalidated latches as PortError::Failed"
        );
    }

    #[test]
    fn cpal_split_halves_are_send() {
        fn assert_send<T: Send>() {}
        assert_send::<CpalDuplexAudio>();
        assert_send::<CpalCapture>();
        assert_send::<CpalPlayback>();
    }
}
