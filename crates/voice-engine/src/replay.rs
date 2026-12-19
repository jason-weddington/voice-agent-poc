//! Deterministic offline WAV decoding and end-to-end [`VoiceEngine`] replay harness.

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use voice_core::SessionState;
use voice_core::TurnId;
use voice_core::ports::{
    AudioChunk, Clock, DuplexAudio, LlmClient, PortError, TranscriberPort, VadPort,
};

use crate::audio::{CAPTURE_TARGET_SAMPLE_RATE_HZ, CaptureResampler};
use crate::engine::{
    AudioCaptureHalf, AudioPlaybackHalf, EnginePorts, VoiceEngine, VoiceEngineConfig,
};
use crate::telemetry::{TelemetryObserver, TurnReport};

const WAV_FORMAT_PCM: u16 = 1;
const WAV_FORMAT_IEEE_FLOAT: u16 = 3;
const WAV_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const PCM_SUBFORMAT_GUID_PREFIX: [u8; 14] = [
    0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// Decoded WAV audio normalized to 16 kHz mono `f32` PCM.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedWav {
    /// Decoded and resampled 16 kHz mono PCM samples in `[-1.0, 1.0]`.
    pub pcm_16khz_mono: Vec<f32>,
    /// Original WAV sample rate in hertz.
    pub source_sample_rate_hz: u32,
    /// Original WAV channel count.
    pub source_channels: u16,
    /// Original WAV bits per sample (`16` or `32`).
    pub source_bits_per_sample: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WavSampleEncoding {
    Pcm16,
    Float32,
}

struct WavFormatChunk {
    encoding: WavSampleEncoding,
    channels: u16,
    sample_rate_hz: u32,
    bits_per_sample: u16,
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Result<u16, PortError> {
    let end = offset
        .checked_add(2)
        .ok_or_else(|| PortError::Failed("WAV offset overflow".to_owned()))?;
    let slice = bytes
        .get(offset..end)
        .ok_or_else(|| PortError::Failed("unexpected EOF while reading WAV u16".to_owned()))?;
    let arr: [u8; 2] = slice
        .try_into()
        .map_err(|_| PortError::Failed("invalid WAV u16 slice".to_owned()))?;
    Ok(u16::from_le_bytes(arr))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32, PortError> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| PortError::Failed("WAV offset overflow".to_owned()))?;
    let slice = bytes
        .get(offset..end)
        .ok_or_else(|| PortError::Failed("unexpected EOF while reading WAV u32".to_owned()))?;
    let arr: [u8; 4] = slice
        .try_into()
        .map_err(|_| PortError::Failed("invalid WAV u32 slice".to_owned()))?;
    Ok(u32::from_le_bytes(arr))
}

fn parse_fmt_chunk(chunk_data: &[u8]) -> Result<WavFormatChunk, PortError> {
    if chunk_data.len() < 16 {
        return Err(PortError::Failed(
            "WAV fmt chunk shorter than 16 bytes".to_owned(),
        ));
    }
    let audio_format = read_u16_le(chunk_data, 0)?;
    let channels = read_u16_le(chunk_data, 2)?;
    let sample_rate_hz = read_u32_le(chunk_data, 4)?;
    let bits_per_sample = read_u16_le(chunk_data, 14)?;

    if channels == 0 || sample_rate_hz == 0 {
        return Err(PortError::Failed(
            "WAV fmt chunk must have non-zero channels and sample rate".to_owned(),
        ));
    }

    let encoding = match (audio_format, bits_per_sample) {
        (WAV_FORMAT_PCM, 16) => WavSampleEncoding::Pcm16,
        (WAV_FORMAT_IEEE_FLOAT, 32) => WavSampleEncoding::Float32,
        (WAV_FORMAT_EXTENSIBLE, 16 | 32) => {
            if chunk_data.len() < 40 {
                return Err(PortError::Failed(
                    "WAV extensible fmt chunk shorter than 40 bytes".to_owned(),
                ));
            }
            let subformat_tag = read_u16_le(chunk_data, 24)?;
            let guid_tail = chunk_data.get(26..40).ok_or_else(|| {
                PortError::Failed("missing WAV extensible subformat GUID".to_owned())
            })?;
            if guid_tail != PCM_SUBFORMAT_GUID_PREFIX {
                return Err(PortError::Failed(
                    "unsupported WAV extensible subformat GUID".to_owned(),
                ));
            }
            match (subformat_tag, bits_per_sample) {
                (WAV_FORMAT_PCM, 16) => WavSampleEncoding::Pcm16,
                (WAV_FORMAT_IEEE_FLOAT, 32) => WavSampleEncoding::Float32,
                _ => {
                    return Err(PortError::Failed(format!(
                        "unsupported WAV extensible format tag {subformat_tag} with {bits_per_sample}-bit samples"
                    )));
                }
            }
        }
        _ => {
            return Err(PortError::Failed(format!(
                "unsupported WAV format tag {audio_format} with {bits_per_sample}-bit samples (expected PCM16 or IEEE F32)"
            )));
        }
    };

    Ok(WavFormatChunk {
        encoding,
        channels,
        sample_rate_hz,
        bits_per_sample,
    })
}

fn decode_interleaved_samples(
    data: &[u8],
    encoding: WavSampleEncoding,
    channels: u16,
) -> Result<Vec<f32>, PortError> {
    let bytes_per_sample = match encoding {
        WavSampleEncoding::Pcm16 => 2_usize,
        WavSampleEncoding::Float32 => 4_usize,
    };
    let frame_bytes = bytes_per_sample
        .checked_mul(usize::from(channels))
        .ok_or_else(|| PortError::Failed("WAV frame byte size overflow".to_owned()))?;
    if frame_bytes == 0 || data.len().checked_rem(frame_bytes) != Some(0) {
        return Err(PortError::Failed(
            "WAV data chunk size is not aligned to complete sample frames".to_owned(),
        ));
    }

    let sample_count = data
        .len()
        .checked_div(bytes_per_sample)
        .ok_or_else(|| PortError::Failed("WAV sample count overflow".to_owned()))?;
    let mut interleaved = Vec::with_capacity(sample_count);

    match encoding {
        WavSampleEncoding::Pcm16 => {
            for pair in data.as_chunks::<2>().0 {
                let raw = i16::from_le_bytes(*pair);
                interleaved.push((f32::from(raw) / 32_768.0_f32).clamp(-1.0_f32, 1.0_f32));
            }
        }
        WavSampleEncoding::Float32 => {
            for quad in data.as_chunks::<4>().0 {
                let raw = f32::from_le_bytes(*quad);
                interleaved.push(if raw.is_finite() {
                    raw.clamp(-1.0_f32, 1.0_f32)
                } else {
                    0.0_f32
                });
            }
        }
    }

    Ok(interleaved)
}

/// Decodes in-memory RIFF/WAVE bytes into 16 kHz mono `f32` PCM.
///
/// 16 kHz mono PCM16 inputs are decoded directly without resampling; multi-channel or non-16 kHz
/// PCM16/F32 inputs are downmixed and resampled via [`CaptureResampler::to_16khz_mono`].
///
/// # Errors
///
/// Returns [`PortError::Failed`] if the WAV header is invalid, truncated, missing `fmt `/`data`,
/// or uses an unsupported sample encoding.
pub fn decode_wav_bytes_to_16khz_mono(bytes: &[u8]) -> Result<DecodedWav, PortError> {
    if bytes.len() < 12 {
        return Err(PortError::Failed(
            "WAV input shorter than 12-byte RIFF header".to_owned(),
        ));
    }
    if bytes.get(0..4) != Some(b"RIFF") || bytes.get(8..12) != Some(b"WAVE") {
        return Err(PortError::Failed(
            "input is not a valid RIFF/WAVE file".to_owned(),
        ));
    }

    let declared_riff_end = usize::try_from(read_u32_le(bytes, 4)?)
        .ok()
        .and_then(|sz| sz.checked_add(8))
        .unwrap_or(bytes.len())
        .min(bytes.len());

    let mut fmt_chunk: Option<WavFormatChunk> = None;
    let mut data_slice: Option<&[u8]> = None;
    let mut cursor = 12_usize;

    while cursor.saturating_add(8) <= declared_riff_end {
        let chunk_id = bytes
            .get(cursor..cursor.saturating_add(4))
            .ok_or_else(|| PortError::Failed("truncated WAV chunk header".to_owned()))?;
        let chunk_size = usize::try_from(read_u32_le(bytes, cursor.saturating_add(4))?)
            .map_err(|err| PortError::Failed(format!("WAV chunk size overflow: {err}")))?;
        let data_start = cursor.saturating_add(8);
        let data_end = data_start
            .checked_add(chunk_size)
            .ok_or_else(|| PortError::Failed("WAV chunk bounds overflow".to_owned()))?;
        let chunk_data = bytes
            .get(data_start..data_end)
            .ok_or_else(|| PortError::Failed("truncated WAV chunk payload".to_owned()))?;

        if chunk_id == b"fmt " {
            fmt_chunk = Some(parse_fmt_chunk(chunk_data)?);
        } else if chunk_id == b"data" {
            data_slice = Some(chunk_data);
        }

        let padded_size = chunk_size.saturating_add(chunk_size & 1);
        cursor = data_start.saturating_add(padded_size);
        if fmt_chunk.is_some() && data_slice.is_some() {
            break;
        }
    }

    let fmt = fmt_chunk.ok_or_else(|| PortError::Failed("WAV missing fmt chunk".to_owned()))?;
    let raw_data =
        data_slice.ok_or_else(|| PortError::Failed("WAV missing data chunk".to_owned()))?;

    let interleaved = decode_interleaved_samples(raw_data, fmt.encoding, fmt.channels)?;

    let pcm_16khz_mono = if fmt.sample_rate_hz == CAPTURE_TARGET_SAMPLE_RATE_HZ && fmt.channels == 1
    {
        interleaved
    } else {
        let mut resampler = CaptureResampler::to_16khz_mono(fmt.sample_rate_hz, fmt.channels)?;
        let mut out = Vec::new();
        resampler.process_interleaved(&interleaved, &mut out)?;
        // Flush any partial sinc resampler tail by feeding up to 20 ms of zero-padded frames.
        let tail_frames = usize::try_from(fmt.sample_rate_hz.saturating_div(50)).unwrap_or(320);
        let tail_samples = tail_frames
            .max(64)
            .saturating_mul(usize::from(fmt.channels));
        let silence_pad = vec![0.0_f32; tail_samples];
        resampler.process_interleaved(&silence_pad, &mut out)?;
        let total_frames = interleaved
            .len()
            .checked_div(usize::from(fmt.channels))
            .unwrap_or(0);
        let target_frames = u64::from(u32::try_from(total_frames).unwrap_or(u32::MAX))
            .saturating_mul(u64::from(CAPTURE_TARGET_SAMPLE_RATE_HZ))
            .div_ceil(u64::from(fmt.sample_rate_hz));
        let expected_len = usize::try_from(target_frames).unwrap_or(out.len());
        out.truncate(expected_len);
        out
    };

    Ok(DecodedWav {
        pcm_16khz_mono,
        source_sample_rate_hz: fmt.sample_rate_hz,
        source_channels: fmt.channels,
        source_bits_per_sample: fmt.bits_per_sample,
    })
}

/// Reads and decodes a WAV file from `path` into 16 kHz mono `f32` PCM.
///
/// # Errors
///
/// Returns [`PortError::Failed`] if reading the file fails or decoding fails.
pub fn decode_wav_to_16khz_mono(path: impl AsRef<Path>) -> Result<DecodedWav, PortError> {
    let bytes = fs::read(path.as_ref()).map_err(|err| {
        PortError::Failed(format!(
            "failed to read WAV file `{}`: {err}",
            path.as_ref().display()
        ))
    })?;
    decode_wav_bytes_to_16khz_mono(&bytes)
}

/// Encodes interleaved `f32` PCM samples into a 16-bit PCM RIFF/WAVE byte buffer.
///
/// # Errors
///
/// Returns [`PortError::Failed`] if `sample_rate_hz` or `channels` is zero, or if `samples` is
/// misaligned or exceeds the 32-bit RIFF byte limit.
pub fn encode_pcm16_wav(
    samples: &[f32],
    sample_rate_hz: u32,
    channels: u16,
) -> Result<Vec<u8>, PortError> {
    if sample_rate_hz == 0 || channels == 0 {
        return Err(PortError::Failed(
            "WAV sample_rate_hz and channels must be positive".to_owned(),
        ));
    }
    if samples.len().checked_rem(usize::from(channels)) != Some(0) {
        return Err(PortError::Failed(
            "WAV samples length must be divisible by channels".to_owned(),
        ));
    }
    let data_bytes = samples
        .len()
        .checked_mul(2)
        .ok_or_else(|| PortError::Failed("WAV data length overflow".to_owned()))?;
    let data_bytes_u32 = u32::try_from(data_bytes)
        .map_err(|_| PortError::Failed("WAV payload exceeds 4 GiB RIFF limit".to_owned()))?;
    let riff_size = 36_u32
        .checked_add(data_bytes_u32)
        .ok_or_else(|| PortError::Failed("WAV RIFF size overflow".to_owned()))?;
    let block_align = channels
        .checked_mul(2)
        .ok_or_else(|| PortError::Failed("WAV block align overflow".to_owned()))?;
    let byte_rate = sample_rate_hz
        .checked_mul(u32::from(block_align))
        .ok_or_else(|| PortError::Failed("WAV byte rate overflow".to_owned()))?;

    let mut out = Vec::with_capacity(44_usize.saturating_add(data_bytes));
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&WAV_FORMAT_PCM.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate_hz.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16_u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes_u32.to_le_bytes());

    for &sample in samples {
        let clamped = if sample.is_finite() {
            sample.clamp(-1.0_f32, 1.0_f32)
        } else {
            0.0_f32
        };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "clamped to [-1.0, 1.0] * 32767.0 fits cleanly inside i16"
        )]
        #[expect(
            clippy::as_conversions,
            reason = "converting bounded [-32767.0, 32767.0] f32 sample to i16 PCM"
        )]
        let pcm_i16 = (clamped * 32_767.0_f32).round() as i16;
        out.extend_from_slice(&pcm_i16.to_le_bytes());
    }

    Ok(out)
}

#[derive(Debug, Default)]
struct ReplayPlaybackLog {
    played_chunks: Vec<(TurnId, AudioChunk)>,
    flushed_turns: Vec<TurnId>,
    total_playback_samples: usize,
}

/// Offline [`DuplexAudio`] adapter feeding pre-decoded 16 kHz mono WAV frames and capturing playback.
#[derive(Debug)]
pub struct ReplayDuplexAudio {
    capture_chunks: VecDeque<AudioChunk>,
    playback_rate_hz: u32,
    log: Arc<Mutex<ReplayPlaybackLog>>,
}

impl ReplayDuplexAudio {
    /// Builds a replay adapter from 16 kHz mono PCM, splitting into `frame_samples` chunks and
    /// appending `trailing_silence_frames` zero frames so trailing speech hits silence hysteresis.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if `frame_samples` is zero.
    pub fn from_16khz_mono(
        pcm: &[f32],
        frame_samples: usize,
        trailing_silence_frames: usize,
        playback_rate_hz: u32,
    ) -> Result<Self, PortError> {
        if frame_samples == 0 || playback_rate_hz == 0 {
            return Err(PortError::Failed(
                "ReplayDuplexAudio frame_samples and playback_rate_hz must be positive".to_owned(),
            ));
        }

        let mut capture_chunks = VecDeque::new();
        for chunk in pcm.chunks(frame_samples) {
            let mut buf = chunk.to_vec();
            if buf.len() < frame_samples {
                buf.resize(frame_samples, 0.0_f32);
            }
            capture_chunks.push_back(AudioChunk {
                pcm: buf,
                sample_rate_hz: CAPTURE_TARGET_SAMPLE_RATE_HZ,
            });
        }
        for _ in 0..trailing_silence_frames {
            capture_chunks.push_back(AudioChunk {
                pcm: vec![0.0_f32; frame_samples],
                sample_rate_hz: CAPTURE_TARGET_SAMPLE_RATE_HZ,
            });
        }

        Ok(Self {
            capture_chunks,
            playback_rate_hz,
            log: Arc::new(Mutex::new(ReplayPlaybackLog::default())),
        })
    }

    /// Returns total playback samples written across all turns so far.
    #[must_use]
    pub fn total_playback_samples(&self) -> usize {
        self.log
            .lock()
            .map_or(0, |guard| guard.total_playback_samples)
    }

    /// Returns a cloned snapshot of all flushed turn identifiers.
    #[must_use]
    pub fn flushed_turns(&self) -> Vec<TurnId> {
        self.log
            .lock()
            .map_or_else(|_| Vec::new(), |guard| guard.flushed_turns.clone())
    }

    /// Splits this replay adapter into [`ReplayCapture`] and [`ReplayPlayback`] halves for [`VoiceEngine`].
    #[must_use]
    pub fn into_halves(self) -> (ReplayCapture, ReplayPlayback, ReplayLogHandle) {
        let log_handle = ReplayLogHandle {
            log: Arc::clone(&self.log),
        };
        let capture = ReplayCapture {
            capture_chunks: self.capture_chunks,
            log: Arc::clone(&self.log),
        };
        let playback = ReplayPlayback {
            playback_rate_hz: self.playback_rate_hz,
            log: self.log,
        };
        (capture, playback, log_handle)
    }
}

impl DuplexAudio for ReplayDuplexAudio {
    fn capture_sample_rate_hz(&self) -> u32 {
        CAPTURE_TARGET_SAMPLE_RATE_HZ
    }

    fn playback_sample_rate_hz(&self) -> u32 {
        self.playback_rate_hz
    }

    fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError> {
        Ok(self.capture_chunks.pop_front())
    }

    fn write_playback(&mut self, turn_id: TurnId, chunk: &AudioChunk) -> Result<(), PortError> {
        let mut guard = self
            .log
            .lock()
            .map_err(|_| PortError::Failed("replay log mutex poisoned".to_owned()))?;
        guard.total_playback_samples = guard.total_playback_samples.saturating_add(chunk.pcm.len());
        guard.played_chunks.push((turn_id, chunk.clone()));
        Ok(())
    }

    fn flush_playback(&mut self, turn_id: TurnId) -> Result<(), PortError> {
        let mut guard = self
            .log
            .lock()
            .map_err(|_| PortError::Failed("replay log mutex poisoned".to_owned()))?;
        guard.flushed_turns.push(turn_id);
        Ok(())
    }
}

/// Read-only handle to recorded replay playback stats after engine completion.
#[derive(Debug, Clone)]
pub struct ReplayLogHandle {
    log: Arc<Mutex<ReplayPlaybackLog>>,
}

impl ReplayLogHandle {
    /// Returns total playback samples written across all turns.
    #[must_use]
    pub fn total_playback_samples(&self) -> usize {
        self.log
            .lock()
            .map_or(0, |guard| guard.total_playback_samples)
    }

    /// Returns recorded flushed turn identifiers.
    #[must_use]
    pub fn flushed_turns(&self) -> Vec<TurnId> {
        self.log
            .lock()
            .map_or_else(|_| Vec::new(), |guard| guard.flushed_turns.clone())
    }
}

/// Capture half of [`ReplayDuplexAudio`] signaling deterministic EOF once all WAV frames are read.
#[derive(Debug)]
pub struct ReplayCapture {
    capture_chunks: VecDeque<AudioChunk>,
    log: Arc<Mutex<ReplayPlaybackLog>>,
}

impl AudioCaptureHalf for ReplayCapture {
    fn capture_sample_rate_hz(&self) -> u32 {
        CAPTURE_TARGET_SAMPLE_RATE_HZ
    }

    fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError> {
        Ok(self.capture_chunks.pop_front())
    }

    fn flush_playback(&mut self, turn_id: TurnId) -> Result<(), PortError> {
        let mut guard = self
            .log
            .lock()
            .map_err(|_| PortError::Failed("replay log mutex poisoned".to_owned()))?;
        guard.flushed_turns.push(turn_id);
        Ok(())
    }

    fn is_capture_eof(&self) -> bool {
        self.capture_chunks.is_empty()
    }
}

/// Playback half of [`ReplayDuplexAudio`] recording synthesized slices synchronously.
#[derive(Debug)]
pub struct ReplayPlayback {
    playback_rate_hz: u32,
    log: Arc<Mutex<ReplayPlaybackLog>>,
}

impl AudioPlaybackHalf for ReplayPlayback {
    fn playback_sample_rate_hz(&self) -> u32 {
        self.playback_rate_hz
    }

    fn write_playback_slice(
        &mut self,
        turn_id: TurnId,
        chunk: &AudioChunk,
        _max_wait: Duration,
    ) -> Result<bool, PortError> {
        let mut guard = self
            .log
            .lock()
            .map_err(|_| PortError::Failed("replay log mutex poisoned".to_owned()))?;
        guard.total_playback_samples = guard.total_playback_samples.saturating_add(chunk.pcm.len());
        guard.played_chunks.push((turn_id, chunk.clone()));
        Ok(true)
    }
}

/// Summary returned by [`run_replay_with_ports`] and [`run_replay_file_with_ports`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaySummary {
    /// Decoded 16 kHz input audio duration in milliseconds.
    pub input_duration_ms: u64,
    /// Original WAV sample rate in hertz.
    pub source_sample_rate_hz: u32,
    /// Original WAV channel count.
    pub source_channels: u16,
    /// Per-turn telemetry reports recorded during replay.
    pub turns: Vec<TurnReport>,
    /// Total synthesized PCM samples written to replay playback.
    pub playback_samples_written: usize,
    /// Final [`SessionState`] when replay concluded.
    pub final_state: SessionState,
}

/// Decodes in-memory `wav_bytes` and drives [`VoiceEngine`] deterministically to completion.
///
/// # Errors
///
/// Returns [`PortError`] if WAV decoding fails, configuration is invalid, or [`VoiceEngine`] fails.
pub fn run_replay_with_ports<V, A, L, T, K, O>(
    wav_bytes: &[u8],
    config: VoiceEngineConfig,
    ports: EnginePorts<V, A, L, T>,
    clock: K,
    observer: O,
) -> Result<ReplaySummary, PortError>
where
    V: VadPort + Send + 'static,
    A: TranscriberPort + Send + 'static,
    L: LlmClient + Send + 'static,
    T: crate::engine::TtsWorkerSource,
    K: Clock + Send + 'static,
    O: TelemetryObserver + 'static,
{
    config.validate()?;
    let decoded = decode_wav_bytes_to_16khz_mono(wav_bytes)?;
    let input_duration_ms = u64::try_from(decoded.pcm_16khz_mono.len())
        .unwrap_or(u64::MAX)
        .saturating_mul(1_000)
        .checked_div(u64::from(CAPTURE_TARGET_SAMPLE_RATE_HZ))
        .unwrap_or(0);
    let trailing_silence = config.session.silence_hysteresis_frames.saturating_add(2);
    let replay_audio = ReplayDuplexAudio::from_16khz_mono(
        &decoded.pcm_16khz_mono,
        config.session.frame_samples,
        trailing_silence,
        24_000,
    )?;
    let (capture, playback, log_handle) = replay_audio.into_halves();
    let handle = VoiceEngine::spawn_split(config, capture, playback, ports, clock, observer)?;
    let summary = handle.join()?;
    Ok(ReplaySummary {
        input_duration_ms,
        source_sample_rate_hz: decoded.source_sample_rate_hz,
        source_channels: decoded.source_channels,
        turns: summary.reports,
        playback_samples_written: log_handle.total_playback_samples(),
        final_state: summary.final_state,
    })
}

/// Reads a WAV file from `wav_path` and runs deterministic [`VoiceEngine`] replay.
///
/// # Errors
///
/// Propagates file read, WAV decode, configuration, and [`VoiceEngine`] errors.
pub fn run_replay_file_with_ports<V, A, L, T, K, O>(
    wav_path: impl AsRef<Path>,
    config: VoiceEngineConfig,
    ports: EnginePorts<V, A, L, T>,
    clock: K,
    observer: O,
) -> Result<ReplaySummary, PortError>
where
    V: VadPort + Send + 'static,
    A: TranscriberPort + Send + 'static,
    L: LlmClient + Send + 'static,
    T: crate::engine::TtsWorkerSource,
    K: Clock + Send + 'static,
    O: TelemetryObserver + 'static,
{
    let bytes = fs::read(wav_path.as_ref()).map_err(|err| {
        PortError::Failed(format!(
            "failed to read replay WAV `{}`: {err}",
            wav_path.as_ref().display()
        ))
    })?;
    run_replay_with_ports(&bytes, config, ports, clock, observer)
}

#[cfg(test)]
mod tests {
    use voice_core::ports::TtsEngine;
    use voice_core::ports::{CancelCheck, VadFrames, VadInfo};
    use voice_core::{ChatMessage, ResponderEvent};

    use super::*;
    use crate::MonotonicClock;
    use crate::telemetry::VecTelemetryObserver;

    struct EnergyVad {
        frame_samples: usize,
        next_frame: u64,
    }

    impl EnergyVad {
        const fn new(frame_samples: usize) -> Self {
            Self {
                frame_samples,
                next_frame: 0,
            }
        }
    }

    impl VadPort for EnergyVad {
        fn info(&self) -> VadInfo {
            VadInfo {
                sample_rate: CAPTURE_TARGET_SAMPLE_RATE_HZ,
                frame_samples: self.frame_samples,
            }
        }

        fn feed(&mut self, samples: &[f32]) -> Result<VadFrames, PortError> {
            let peak = samples
                .iter()
                .copied()
                .map(f32::abs)
                .fold(0.0_f32, f32::max);
            let prob = if peak >= 0.05 { 0.95 } else { 0.05 };
            let first_frame = self.next_frame;
            self.next_frame = self.next_frame.saturating_add(1);
            Ok(VadFrames {
                probs: vec![prob],
                first_frame,
            })
        }

        fn flush(&mut self) {}
        fn reset(&mut self) {
            self.next_frame = 0;
        }
    }

    struct ScriptedTranscriber {
        reply: String,
    }

    impl TranscriberPort for ScriptedTranscriber {
        fn transcribe(
            &mut self,
            _turn_id: TurnId,
            _pcm: &[f32],
            _sample_rate_hz: u32,
        ) -> Result<String, PortError> {
            Ok(self.reply.clone())
        }
    }

    struct ScriptedLlm {
        events: Vec<ResponderEvent>,
    }

    impl LlmClient for ScriptedLlm {
        fn stream_response(
            &mut self,
            turn_id: TurnId,
            _messages: &[ChatMessage],
            cancel: &dyn CancelCheck,
            on_event: &mut dyn FnMut(ResponderEvent),
        ) -> Result<(), PortError> {
            for ev in &self.events {
                if cancel.is_cancelled(turn_id) {
                    return Err(PortError::Cancelled);
                }
                on_event(ev.clone());
            }
            Ok(())
        }
    }

    struct ScriptedTts {
        chunk_samples: usize,
    }

    impl TtsEngine for ScriptedTts {
        fn synthesize_clause(
            &mut self,
            turn_id: TurnId,
            _clause_text: &str,
            cancel: &dyn CancelCheck,
            on_chunk: &mut dyn FnMut(AudioChunk),
        ) -> Result<(), PortError> {
            if cancel.is_cancelled(turn_id) {
                return Err(PortError::Cancelled);
            }
            on_chunk(AudioChunk {
                pcm: vec![0.25_f32; self.chunk_samples],
                sample_rate_hz: 24_000,
            });
            Ok(())
        }
    }

    fn encode_f32_wav_with_unknown_chunk(samples: &[f32], rate: u32, channels: u16) -> Vec<u8> {
        let data_bytes = u32::try_from(samples.len().saturating_mul(4)).expect("fits u32");
        let block_align = channels.saturating_mul(4);
        let byte_rate = rate.saturating_mul(u32::from(block_align));
        // Include a 5-byte JUNK chunk (padded to 6 bytes) before data to test alignment skipping.
        let riff_size = data_bytes.saturating_add(4 + 24 + 14 + 8);
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_size.to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16_u32.to_le_bytes());
        out.extend_from_slice(&WAV_FORMAT_IEEE_FLOAT.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&32_u16.to_le_bytes());
        out.extend_from_slice(b"JUNK");
        out.extend_from_slice(&5_u32.to_le_bytes());
        out.extend_from_slice(b"abcde\0");
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        for &s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    #[test]
    fn wav_decoder_handles_16k_mono_48k_stereo_f32_and_rejects_malformed_inputs() {
        // 16 kHz mono PCM16 direct path.
        let mono_16k: Vec<f32> = (0..1_600)
            .map(|i| if i < 800 { 0.5 } else { -0.25 })
            .collect();
        let wav_16k = encode_pcm16_wav(&mono_16k, 16_000, 1).expect("encode 16k wav");
        let decoded_16k = decode_wav_bytes_to_16khz_mono(&wav_16k).expect("decode 16k wav");
        assert_eq!(decoded_16k.source_sample_rate_hz, 16_000, "16k rate");
        assert_eq!(decoded_16k.source_channels, 1, "mono channels");
        assert_eq!(decoded_16k.source_bits_per_sample, 16, "16-bit PCM");
        assert_eq!(
            decoded_16k.pcm_16khz_mono.len(),
            1_600,
            "16k mono length preserved"
        );
        assert!(
            (decoded_16k.pcm_16khz_mono[10] - 0.5).abs() < 1e-3,
            "16k mono amplitude preserved"
        );

        // 48 kHz stereo PCM16 resampled via CaptureResampler::to_16khz_mono.
        let mut stereo_48k = Vec::with_capacity(48_000);
        for idx in 0..24_000_u32 {
            let t = f32::from(u16::try_from(idx % 48_000).expect("fits u16")) / 48_000.0;
            let s = 0.4 * (core::f32::consts::TAU * 440.0 * t).sin();
            stereo_48k.push(s);
            stereo_48k.push(s);
        }
        let wav_48k = encode_pcm16_wav(&stereo_48k, 48_000, 2).expect("encode 48k stereo wav");
        let decoded_48k = decode_wav_bytes_to_16khz_mono(&wav_48k).expect("decode 48k stereo wav");
        assert_eq!(decoded_48k.source_sample_rate_hz, 48_000, "48k rate");
        assert_eq!(decoded_48k.source_channels, 2, "stereo channels");
        assert_eq!(
            decoded_48k.pcm_16khz_mono.len(),
            8_000,
            "500 ms at 48 kHz resamples to 8000 samples at 16 kHz"
        );

        // 24 kHz mono IEEE F32 with odd-length JUNK chunk.
        let f32_24k = vec![0.25_f32; 2_400];
        let wav_f32 = encode_f32_wav_with_unknown_chunk(&f32_24k, 24_000, 1);
        let decoded_f32 = decode_wav_bytes_to_16khz_mono(&wav_f32).expect("decode 24k f32 wav");
        assert_eq!(decoded_f32.source_sample_rate_hz, 24_000, "24k rate");
        assert_eq!(decoded_f32.source_bits_per_sample, 32, "32-bit float");
        assert_eq!(
            decoded_f32.pcm_16khz_mono.len(),
            1_600,
            "100 ms at 24 kHz resamples to 1600 samples at 16 kHz"
        );

        // Malformed inputs fail cleanly.
        assert!(
            decode_wav_bytes_to_16khz_mono(b"not a wav").is_err(),
            "non-RIFF rejected"
        );
        assert!(
            decode_wav_bytes_to_16khz_mono(b"RIFF\x04\x00\x00\x00WAVE").is_err(),
            "missing fmt/data rejected"
        );
    }

    #[test]
    fn replay_drives_voice_engine_deterministically_for_speech_and_silence() {
        let mut pcm = vec![0.0_f32; 512 * 4]; // 4 silent pre-roll frames
        pcm.extend(vec![0.4_f32; 512 * 4]); // 4 voiced frames (> onset_voiced_frames = 2)
        let wav = encode_pcm16_wav(&pcm, 16_000, 1).expect("encode speech wav");

        let ports = EnginePorts {
            vad: EnergyVad::new(512),
            transcriber: ScriptedTranscriber {
                reply: "What time is it?".to_owned(),
            },
            llm: ScriptedLlm {
                events: vec![
                    ResponderEvent::TextDelta("It is noon. ".to_owned()),
                    ResponderEvent::TextDelta("Have a great day.".to_owned()),
                    ResponderEvent::TurnComplete,
                ],
            },
            tts: ScriptedTts { chunk_samples: 480 },
        };

        let cfg = VoiceEngineConfig {
            poll_interval: Duration::from_millis(1),
            ..VoiceEngineConfig::default()
        };
        let summary = run_replay_with_ports(
            &wav,
            cfg.clone(),
            ports,
            MonotonicClock::new(),
            VecTelemetryObserver::new(),
        )
        .expect("replay succeeds");

        assert_eq!(summary.turns.len(), 1, "one turn completed in replay");
        assert_eq!(
            summary.final_state,
            SessionState::Idle,
            "replay ends in Idle"
        );
        assert!(
            summary.playback_samples_written >= 960,
            "two synthesized clauses wrote playback samples"
        );
        assert!(
            summary.turns[0].mouth_to_ear_ms.is_some(),
            "replay records mouth_to_ear_ms"
        );

        // Pure silence WAV produces zero turns and exits cleanly.
        let silent_wav = encode_pcm16_wav(&vec![0.0_f32; 512 * 6], 16_000, 1).expect("silent wav");
        let silent_ports = EnginePorts {
            vad: EnergyVad::new(512),
            transcriber: ScriptedTranscriber {
                reply: String::new(),
            },
            llm: ScriptedLlm { events: Vec::new() },
            tts: ScriptedTts { chunk_samples: 240 },
        };
        let silent_summary = run_replay_with_ports(
            &silent_wav,
            cfg,
            silent_ports,
            MonotonicClock::new(),
            VecTelemetryObserver::new(),
        )
        .expect("silent replay succeeds");
        assert!(silent_summary.turns.is_empty(), "silence produces no turns");
        assert_eq!(
            silent_summary.final_state,
            SessionState::Idle,
            "silent replay ends in Idle"
        );

        // Exercise ReplayDuplexAudio DuplexAudio impl directly.
        let mut duplex = ReplayDuplexAudio::from_16khz_mono(&pcm, 512, 2, 24_000)
            .expect("replay duplex constructs");
        assert_eq!(duplex.capture_sample_rate_hz(), 16_000, "capture rate 16k");
        assert_eq!(duplex.playback_sample_rate_hz(), 24_000, "playback rate");
        let mut count = 0_usize;
        while duplex.read_capture().expect("read succeeds").is_some() {
            count = count.saturating_add(1);
        }
        assert_eq!(count, 10, "8 audio + 2 trailing silence chunks");
        duplex
            .write_playback(
                TurnId::new(1),
                &AudioChunk {
                    pcm: vec![0.1; 10],
                    sample_rate_hz: 24_000,
                },
            )
            .expect("write succeeds");
        duplex
            .flush_playback(TurnId::new(1))
            .expect("flush succeeds");
        assert_eq!(duplex.total_playback_samples(), 10, "10 samples logged");
        assert_eq!(duplex.flushed_turns(), vec![TurnId::new(1)], "flush logged");
    }
}
