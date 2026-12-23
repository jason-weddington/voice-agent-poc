//! Persistent live session logging (`events.jsonl` and post-AEC `mic.wav`).

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use voice_core::SessionState;
use voice_core::ports::{AudioChunk, PortError};

use crate::engine::AudioCaptureHalf;
use crate::llm::McpConnectReport;
use crate::telemetry::{HeardPhrase, HeardWord, TelemetryObserver, TurnReport};

/// Schema version written into `session_start` records in `events.jsonl`.
pub const SESSION_LOG_SCHEMA_VERSION: u32 = 1;

const WAV_HEADER_BYTES: usize = 44;
const WAV_RIFF_FIXED_BYTES: u32 = 36;
const WAV_FORMAT_PCM: u16 = 1;
const WAV_CHANNELS_MONO: u16 = 1;
const WAV_BITS_PER_SAMPLE: u16 = 16;
const WAV_BLOCK_ALIGN_MONO_PCM16: u16 = 2;
const MAX_RIFF_DATA_BYTES: u32 = u32::MAX - 37;
const MAX_COLLISION_SUFFIX: u32 = 10_000;

/// Metadata recorded in the initial `session_start` entry of `events.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMetadata {
    /// Configured Ollama model tag.
    pub ollama_model: String,
    /// Configured MLX TTS model identifier.
    pub tts_model: String,
    /// Configured MLX TTS voice preset identifier.
    pub tts_voice: String,
    /// Capture sample rate in hertz for `mic.wav`.
    pub sample_rate_hz: u32,
}

/// Serializable mirror of [`voice_core::SessionState`] for `events.jsonl` transition logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LoggedSessionState {
    /// Waiting for user speech onset.
    Idle,
    /// Capturing active user speech until silence hysteresis confirms end-of-turn.
    UserSpeaking,
    /// Transcribing user speech and streaming initial assistant clauses for `turn_id`.
    Thinking {
        /// Active turn identifier.
        turn_id: u64,
    },
    /// Synthesizing or playing assistant speech for `turn_id`.
    Speaking {
        /// Active turn identifier.
        turn_id: u64,
    },
    /// Waiting for background tool or frontier work before speaking a follow-up segment.
    WaitingOnBackground {
        /// Active turn identifier.
        turn_id: u64,
    },
}

impl From<SessionState> for LoggedSessionState {
    fn from(state: SessionState) -> Self {
        match state {
            SessionState::Idle => Self::Idle,
            SessionState::UserSpeaking => Self::UserSpeaking,
            SessionState::Thinking { turn_id } => Self::Thinking {
                turn_id: turn_id.get(),
            },
            SessionState::Speaking { turn_id } => Self::Speaking {
                turn_id: turn_id.get(),
            },
            SessionState::WaitingOnBackground { turn_id } => Self::WaitingOnBackground {
                turn_id: turn_id.get(),
            },
        }
    }
}

/// Tagged single-line JSONL record written to `events.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum SessionLogRecord {
    /// Initial session header written immediately when creating a session log.
    SessionStart {
        /// Schema version for downstream log readers.
        schema_version: u32,
        /// Wall-clock session start time in milliseconds since the Unix epoch.
        started_at_unix_ms: u64,
        /// Configured Ollama model tag.
        ollama_model: String,
        /// Configured MLX TTS model identifier.
        tts_model: String,
        /// Configured MLX TTS voice preset identifier.
        tts_voice: String,
        /// Capture sample rate in hertz for `mic.wav`.
        sample_rate_hz: u32,
    },
    /// Redacted outcome of connecting one MCP server at startup.
    McpConnect {
        /// Configured server name.
        name: String,
        /// Whether the server and its tools were registered.
        status: McpConnectStatus,
        /// Number of tools registered on success.
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_count: Option<usize>,
        /// Stable error category on failure.
        #[serde(skip_serializing_if = "Option::is_none")]
        error_kind: Option<String>,
        /// HTTP status, if the failure had one.
        #[serde(skip_serializing_if = "Option::is_none")]
        http_status: Option<u16>,
        /// Authentication method without credentials.
        auth: String,
        /// Connection time in milliseconds.
        connect_ms: u64,
    },
    /// State machine transition emitted by `voice-core`.
    Transition {
        /// State before the transition.
        previous: LoggedSessionState,
        /// State after the transition.
        next: LoggedSessionState,
        /// Monotonic session timestamp in milliseconds when the transition occurred.
        timestamp_ms: u64,
    },
    /// Concluded turn carrying the full [`TurnReport`].
    Turn {
        /// Full turn telemetry, timestamps, derived latencies, and transcripts.
        #[serde(flatten)]
        report: Box<TurnReport>,
    },
}

/// Outcome recorded for an MCP startup attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpConnectStatus {
    /// The server connected and its tools were registered.
    Connected,
    /// The server or its tools could not be registered.
    Failed,
}

/// Immediately flushed single-line JSONL writer for `events.jsonl`.
#[derive(Debug)]
pub struct SessionLogWriter {
    writer: BufWriter<File>,
}

impl SessionLogWriter {
    /// Creates or truncates an `events.jsonl` file at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if the file cannot be opened for writing.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, PortError> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(path.as_ref())
            .map_err(|err| {
                PortError::Failed(format!(
                    "failed to create session events file `{}`: {err}",
                    path.as_ref().display()
                ))
            })?;
        Ok(Self {
            writer: BufWriter::new(file),
        })
    }

    /// Serializes `record` as one JSON line and flushes immediately to disk.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if JSON serialization, writing, or flushing fails.
    pub fn write_record(&mut self, record: &SessionLogRecord) -> Result<(), PortError> {
        let line = serde_json::to_string(record).map_err(|err| {
            PortError::Failed(format!("failed to serialize session log record: {err}"))
        })?;
        writeln!(self.writer, "{line}")
            .and_then(|()| self.writer.flush())
            .map_err(|err| PortError::Failed(format!("failed to write session log record: {err}")))
    }

    /// Flushes any buffered bytes to the underlying file.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if flushing fails.
    pub fn flush(&mut self) -> Result<(), PortError> {
        self.writer
            .flush()
            .map_err(|err| PortError::Failed(format!("failed to flush session log writer: {err}")))
    }
}

/// [`TelemetryObserver`] wrapper persisting transitions and concluded turns to `events.jsonl`.
#[derive(Debug)]
pub struct SessionLogObserver<O> {
    writer: SessionLogWriter,
    inner: O,
    write_errors: u64,
}

impl<O> SessionLogObserver<O> {
    /// Creates an observer writing tagged JSONL records to `writer` and forwarding to `inner`.
    #[must_use]
    pub const fn new(writer: SessionLogWriter, inner: O) -> Self {
        Self {
            writer,
            inner,
            write_errors: 0,
        }
    }

    /// Returns a shared reference to the wrapped [`TelemetryObserver`].
    #[must_use]
    pub const fn inner(&self) -> &O {
        &self.inner
    }

    /// Returns the count of non-fatal I/O or serialization errors encountered while logging.
    #[must_use]
    pub const fn write_errors(&self) -> u64 {
        self.write_errors
    }

    /// Consumes this observer and returns the wrapped [`TelemetryObserver`].
    #[must_use]
    pub fn into_inner(self) -> O {
        self.inner
    }
}

impl<O: TelemetryObserver> TelemetryObserver for SessionLogObserver<O> {
    fn on_turn_report(&mut self, report: &TurnReport) {
        let record = SessionLogRecord::Turn {
            report: Box::new(report.clone()),
        };
        if self.writer.write_record(&record).is_err() {
            self.write_errors = self.write_errors.saturating_add(1);
        }
        self.inner.on_turn_report(report);
    }

    fn on_transition(&mut self, previous: SessionState, next: SessionState, timestamp_ms: u64) {
        let record = SessionLogRecord::Transition {
            previous: LoggedSessionState::from(previous),
            next: LoggedSessionState::from(next),
            timestamp_ms,
        };
        if self.writer.write_record(&record).is_err() {
            self.write_errors = self.write_errors.saturating_add(1);
        }
        self.inner.on_transition(previous, next, timestamp_ms);
    }

    fn on_phrase_heard(&mut self, phrase: &HeardPhrase) {
        self.inner.on_phrase_heard(phrase);
    }

    fn on_word_heard(&mut self, word: &HeardWord) {
        self.inner.on_word_heard(word);
    }
}

fn f32_to_pcm16(sample: f32) -> i16 {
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
    let pcm = (clamped * 32_767.0_f32).round() as i16;
    pcm
}

fn build_mono_pcm16_header(
    sample_rate_hz: u32,
    data_bytes: u32,
) -> Result<[u8; WAV_HEADER_BYTES], PortError> {
    if sample_rate_hz == 0 {
        return Err(PortError::Failed(
            "WAV sample_rate_hz must be positive".to_owned(),
        ));
    }
    let byte_rate = sample_rate_hz
        .checked_mul(u32::from(WAV_BLOCK_ALIGN_MONO_PCM16))
        .ok_or_else(|| PortError::Failed("WAV byte rate overflow".to_owned()))?;
    let riff_size = WAV_RIFF_FIXED_BYTES
        .checked_add(data_bytes)
        .ok_or_else(|| PortError::Failed("WAV RIFF size overflow".to_owned()))?;

    let mut header = [0_u8; WAV_HEADER_BYTES];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&riff_size.to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16_u32.to_le_bytes());
    header[20..22].copy_from_slice(&WAV_FORMAT_PCM.to_le_bytes());
    header[22..24].copy_from_slice(&WAV_CHANNELS_MONO.to_le_bytes());
    header[24..28].copy_from_slice(&sample_rate_hz.to_le_bytes());
    header[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    header[32..34].copy_from_slice(&WAV_BLOCK_ALIGN_MONO_PCM16.to_le_bytes());
    header[34..36].copy_from_slice(&WAV_BITS_PER_SAMPLE.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    Ok(header)
}

/// Streaming mono 16-bit PCM WAV writer with periodic header patching and `Drop` finalization.
#[derive(Debug)]
pub struct Pcm16WavWriter {
    file: BufWriter<File>,
    sample_rate_hz: u32,
    patch_interval_samples: u64,
    samples_written: u64,
    samples_since_patch: u64,
    data_bytes_written: u32,
    patched_data_bytes: u32,
    pcm_scratch: Vec<u8>,
}

impl Pcm16WavWriter {
    /// Creates a mono 16-bit PCM WAV file at `path` and immediately flushes a 44-byte header.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if `sample_rate_hz` is zero, overflows WAV byte rate, or the
    /// file cannot be created or written.
    pub fn create(path: impl AsRef<Path>, sample_rate_hz: u32) -> Result<Self, PortError> {
        let header = build_mono_pcm16_header(sample_rate_hz, 0)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(path.as_ref())
            .map_err(|err| {
                PortError::Failed(format!(
                    "failed to create session WAV file `{}`: {err}",
                    path.as_ref().display()
                ))
            })?;
        let mut writer = BufWriter::new(file);
        writer
            .write_all(&header)
            .and_then(|()| writer.flush())
            .map_err(|err| {
                PortError::Failed(format!("failed to write initial WAV header: {err}"))
            })?;

        Ok(Self {
            file: writer,
            sample_rate_hz,
            patch_interval_samples: u64::from(sample_rate_hz),
            samples_written: 0,
            samples_since_patch: 0,
            data_bytes_written: 0,
            patched_data_bytes: 0,
            pcm_scratch: Vec::new(),
        })
    }

    /// Encodes `samples` as clamped mono PCM16 bytes and patches the WAV header every ~1 second.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if writing exceeds the 4 GiB RIFF limit or I/O fails.
    pub fn write_samples(&mut self, samples: &[f32]) -> Result<(), PortError> {
        if samples.is_empty() {
            return Ok(());
        }
        let chunk_bytes_usize = samples
            .len()
            .checked_mul(2)
            .ok_or_else(|| PortError::Failed("WAV sample byte length overflow".to_owned()))?;
        let chunk_bytes = u32::try_from(chunk_bytes_usize)
            .map_err(|_| PortError::Failed("WAV write exceeds 4 GiB RIFF limit".to_owned()))?;
        let new_data_bytes = self
            .data_bytes_written
            .checked_add(chunk_bytes)
            .filter(|&total| total <= MAX_RIFF_DATA_BYTES)
            .ok_or_else(|| PortError::Failed("WAV payload exceeds 4 GiB RIFF limit".to_owned()))?;

        self.pcm_scratch.clear();
        self.pcm_scratch.reserve(chunk_bytes_usize);
        for &sample in samples {
            self.pcm_scratch
                .extend_from_slice(&f32_to_pcm16(sample).to_le_bytes());
        }

        self.file
            .write_all(&self.pcm_scratch)
            .map_err(|err| PortError::Failed(format!("failed to write WAV sample bytes: {err}")))?;

        let sample_count = u64::try_from(samples.len()).unwrap_or(u64::MAX);
        self.samples_written = self.samples_written.saturating_add(sample_count);
        self.samples_since_patch = self.samples_since_patch.saturating_add(sample_count);
        self.data_bytes_written = new_data_bytes;

        if self.samples_since_patch >= self.patch_interval_samples {
            self.patch_header()?;
        }

        Ok(())
    }

    /// Flushes buffered sample bytes and updates the on-disk RIFF and `data` chunk byte sizes.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if flushing, seeking, or writing header bytes fails.
    pub fn patch_header(&mut self) -> Result<(), PortError> {
        self.file
            .flush()
            .map_err(|err| PortError::Failed(format!("failed to flush WAV samples: {err}")))?;

        if self.data_bytes_written == self.patched_data_bytes {
            self.samples_since_patch = 0;
            return Ok(());
        }

        let riff_size = WAV_RIFF_FIXED_BYTES
            .checked_add(self.data_bytes_written)
            .ok_or_else(|| PortError::Failed("WAV RIFF size overflow".to_owned()))?;
        let inner = self.file.get_mut();

        let _: u64 = inner
            .seek(SeekFrom::Start(4))
            .map_err(|err| PortError::Failed(format!("failed to seek WAV RIFF size: {err}")))?;
        inner
            .write_all(&riff_size.to_le_bytes())
            .map_err(|err| PortError::Failed(format!("failed to patch WAV RIFF size: {err}")))?;

        let _: u64 = inner
            .seek(SeekFrom::Start(40))
            .map_err(|err| PortError::Failed(format!("failed to seek WAV data size: {err}")))?;
        inner
            .write_all(&self.data_bytes_written.to_le_bytes())
            .map_err(|err| PortError::Failed(format!("failed to patch WAV data size: {err}")))?;

        let _: u64 = inner
            .seek(SeekFrom::End(0))
            .map_err(|err| PortError::Failed(format!("failed to seek WAV end: {err}")))?;
        inner
            .flush()
            .map_err(|err| PortError::Failed(format!("failed to flush WAV header patch: {err}")))?;

        self.patched_data_bytes = self.data_bytes_written;
        self.samples_since_patch = 0;
        Ok(())
    }

    /// Returns the configured WAV sample rate in hertz.
    #[must_use]
    pub const fn sample_rate_hz(&self) -> u32 {
        self.sample_rate_hz
    }

    /// Returns total samples written so far.
    #[must_use]
    pub const fn samples_written(&self) -> u64 {
        self.samples_written
    }

    /// Returns the `data` chunk byte count most recently patched into the WAV header.
    #[must_use]
    pub const fn patched_data_bytes(&self) -> u32 {
        self.patched_data_bytes
    }
}

impl Drop for Pcm16WavWriter {
    fn drop(&mut self) {
        drop(self.patch_header());
    }
}

/// [`AudioCaptureHalf`] decorator tapping every post-AEC capture chunk into `mic.wav`.
#[derive(Debug)]
pub struct RecordingCaptureHalf<C> {
    inner: C,
    writer: Pcm16WavWriter,
    write_errors: u64,
}

impl<C> RecordingCaptureHalf<C> {
    /// Wraps `inner` to record every captured [`AudioChunk`] into `writer`.
    #[must_use]
    pub const fn new(inner: C, writer: Pcm16WavWriter) -> Self {
        Self {
            inner,
            writer,
            write_errors: 0,
        }
    }

    /// Returns a shared reference to the wrapped capture half.
    #[must_use]
    pub const fn inner(&self) -> &C {
        &self.inner
    }

    /// Returns a shared reference to the underlying [`Pcm16WavWriter`].
    #[must_use]
    pub const fn writer(&self) -> &Pcm16WavWriter {
        &self.writer
    }

    /// Returns the count of non-fatal WAV write errors encountered while tapping audio.
    #[must_use]
    pub const fn write_errors(&self) -> u64 {
        self.write_errors
    }

    /// Consumes this wrapper, finalizing the WAV header on drop and returning `inner`.
    #[must_use]
    pub fn into_inner(self) -> C {
        self.inner
    }
}

impl<C: AudioCaptureHalf> AudioCaptureHalf for RecordingCaptureHalf<C> {
    fn capture_sample_rate_hz(&self) -> u32 {
        self.inner.capture_sample_rate_hz()
    }

    fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError> {
        let maybe_chunk = self.inner.read_capture()?;
        if let Some(ref chunk) = maybe_chunk
            && self.writer.write_samples(&chunk.pcm).is_err()
        {
            self.write_errors = self.write_errors.saturating_add(1);
        }
        Ok(maybe_chunk)
    }

    fn flush_playback(&mut self, turn_id: voice_core::TurnId) -> Result<(), PortError> {
        self.inner.flush_playback(turn_id)
    }

    fn set_playback_ducked(&mut self, ducked: bool) {
        self.inner.set_playback_ducked(ducked);
    }

    fn last_rendered_turn_id(&self) -> Option<voice_core::TurnId> {
        self.inner.last_rendered_turn_id()
    }

    fn consumed_samples(&self) -> Option<u64> {
        self.inner.consumed_samples()
    }

    fn is_capture_eof(&self) -> bool {
        self.inner.is_capture_eof()
    }
}

/// Persistent session log bundle owning the session directory, `events.jsonl`, and `mic.wav`.
#[derive(Debug)]
pub struct SessionLog {
    dir: PathBuf,
    events_path: PathBuf,
    mic_wav_path: PathBuf,
    events_writer: SessionLogWriter,
    wav_writer: Pcm16WavWriter,
}

fn utc_components_from_unix_secs(unix_secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = i64::try_from(unix_secs.div_euclid(86_400)).unwrap_or(i64::MAX);
    let secs_of_day = u32::try_from(unix_secs.rem_euclid(86_400)).unwrap_or(0);
    let hour = secs_of_day.div_euclid(3_600);
    let rem_secs = secs_of_day.rem_euclid(3_600);
    let minute = rem_secs.div_euclid(60);
    let second = rem_secs.rem_euclid(60);

    // Howard Hinnant's civil_from_days algorithm (days since 1970-01-01).
    let z = days.saturating_add(719_468);
    let era = if z >= 0 {
        z.div_euclid(146_097)
    } else {
        z.saturating_sub(146_096).div_euclid(146_097)
    };
    let doe_i64 = z.saturating_sub(era.saturating_mul(146_097));
    let doe = u32::try_from(doe_i64).unwrap_or(0);
    let yoe = doe
        .saturating_sub(doe.div_euclid(1_460))
        .saturating_add(doe.div_euclid(36_524))
        .saturating_sub(doe.div_euclid(146_096))
        .div_euclid(365);
    let y = i64::from(yoe).saturating_add(era.saturating_mul(400));
    let doy = doe.saturating_sub(
        365_u32
            .saturating_mul(yoe)
            .saturating_add(yoe.div_euclid(4))
            .saturating_sub(yoe.div_euclid(100)),
    );
    let mp = 5_u32.saturating_mul(doy).saturating_add(2).div_euclid(153);
    let day = doy
        .saturating_sub(153_u32.saturating_mul(mp).saturating_add(2).div_euclid(5))
        .saturating_add(1);
    let month = if mp < 10 {
        mp.saturating_add(3)
    } else {
        mp.saturating_sub(9)
    };
    let year = if month <= 2 { y.saturating_add(1) } else { y };
    (year, month, day, hour, minute, second)
}

fn format_utc_stamp(unix_secs: u64) -> String {
    let (year, month, day, hour, minute, second) = utc_components_from_unix_secs(unix_secs);
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z")
}

fn create_unique_session_dir(base_dir: &Path, stem: &str) -> Result<PathBuf, PortError> {
    fs::create_dir_all(base_dir).map_err(|err| {
        PortError::Failed(format!(
            "failed to prepare session log directory `{}`: {err}",
            base_dir.display()
        ))
    })?;

    for suffix in 0..=MAX_COLLISION_SUFFIX {
        let name = if suffix == 0 {
            stem.to_owned()
        } else {
            format!("{stem}-{suffix}")
        };
        let candidate = base_dir.join(name);
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(PortError::Failed(format!(
                    "failed to create session directory `{}`: {err}",
                    candidate.display()
                )));
            }
        }
    }

    Err(PortError::Failed(format!(
        "exhausted unique session directory suffixes under `{}` for stamp `{stem}`",
        base_dir.display()
    )))
}

impl SessionLog {
    pub(crate) fn write_mcp_reports(
        &mut self,
        reports: &[McpConnectReport],
    ) -> Result<(), PortError> {
        for report in reports {
            let (name, status, tool_count, error_kind, http_status, auth, connect_ms) = match report
            {
                McpConnectReport::Connected {
                    name,
                    tools,
                    auth,
                    connect_ms,
                    ..
                } => (
                    name,
                    McpConnectStatus::Connected,
                    Some(tools.len()),
                    None,
                    None,
                    auth,
                    connect_ms,
                ),
                McpConnectReport::Failed {
                    name,
                    error_kind,
                    http_status,
                    auth,
                    connect_ms,
                    ..
                } => (
                    name,
                    McpConnectStatus::Failed,
                    None,
                    Some((*error_kind).to_owned()),
                    *http_status,
                    auth,
                    connect_ms,
                ),
            };
            self.events_writer
                .write_record(&SessionLogRecord::McpConnect {
                    name: name.clone(),
                    status,
                    tool_count,
                    error_kind,
                    http_status,
                    auth: (*auth).to_owned(),
                    connect_ms: *connect_ms,
                })?;
        }
        Ok(())
    }

    /// Creates a new collision-safe UTC-timestamped session directory under `base_dir`,
    /// writes the initial `session_start` line to `events.jsonl`, and initializes `mic.wav`.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if `metadata.sample_rate_hz` is zero, `base_dir` cannot be
    /// created or is not a directory, or `events.jsonl` / `mic.wav` cannot be initialized.
    pub fn create(
        base_dir: impl AsRef<Path>,
        metadata: SessionMetadata,
    ) -> Result<Self, PortError> {
        Self::create_at(base_dir, metadata, SystemTime::now())
    }

    /// Creates a session log anchored at an explicit `started_at` timestamp (for deterministic tests).
    ///
    /// # Errors
    ///
    /// Propagates validation, directory creation, and initial file creation failures.
    pub fn create_at(
        base_dir: impl AsRef<Path>,
        metadata: SessionMetadata,
        started_at: SystemTime,
    ) -> Result<Self, PortError> {
        if metadata.sample_rate_hz == 0 {
            return Err(PortError::Failed(
                "session log sample_rate_hz must be positive".to_owned(),
            ));
        }

        let elapsed = started_at.duration_since(UNIX_EPOCH).unwrap_or_default();
        let started_at_unix_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        let stamp = format_utc_stamp(elapsed.as_secs());

        let dir = create_unique_session_dir(base_dir.as_ref(), &stamp)?;
        let events_path = dir.join("events.jsonl");
        let mic_wav_path = dir.join("mic.wav");

        let mut events_writer = SessionLogWriter::create(&events_path)?;
        events_writer.write_record(&SessionLogRecord::SessionStart {
            schema_version: SESSION_LOG_SCHEMA_VERSION,
            started_at_unix_ms,
            ollama_model: metadata.ollama_model,
            tts_model: metadata.tts_model,
            tts_voice: metadata.tts_voice,
            sample_rate_hz: metadata.sample_rate_hz,
        })?;
        let wav_writer = Pcm16WavWriter::create(&mic_wav_path, metadata.sample_rate_hz)?;

        Ok(Self {
            dir,
            events_path,
            mic_wav_path,
            events_writer,
            wav_writer,
        })
    }

    /// Returns the created session directory path.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Returns the path to `events.jsonl` inside the session directory.
    #[must_use]
    pub fn events_path(&self) -> &Path {
        &self.events_path
    }

    /// Returns the path to `mic.wav` inside the session directory.
    #[must_use]
    pub fn mic_wav_path(&self) -> &Path {
        &self.mic_wav_path
    }

    /// Splits this bundle into the `events.jsonl` writer and `mic.wav` writer.
    #[must_use]
    pub fn into_parts(self) -> (SessionLogWriter, Pcm16WavWriter) {
        (self.events_writer, self.wav_writer)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tempfile::tempdir;
    use voice_core::{TurnId, TurnOutcome, TurnTimings};

    use super::*;
    use crate::replay::decode_wav_to_16khz_mono;
    use crate::telemetry::VecTelemetryObserver;

    #[test]
    fn startup_mcp_records_only_structured_outcomes() {
        let dir = tempfile::tempdir().expect("temporary session folder");
        let mut log = SessionLog::create(dir.path(), sample_metadata()).expect("session log");
        log.write_mcp_reports(&[
            McpConnectReport::Connected {
                name: "dictionary+v2".to_owned(),
                tools: vec!["lookup".to_owned()],
                protocol_version: String::new(),
                server_name: None,
                server_version: None,
                auth: "none",
                connect_ms: 10,
            },
            McpConnectReport::Failed {
                name: "tutor".to_owned(),
                error: "https://example.invalid/mcp bearer-secret custom-header-value raw-response-body".to_owned(),
                error_kind: "http_status",
                http_status: Some(405),
                auth: "bearer",
                connect_ms: 20,
            },
        ]).expect("write startup outcomes");
        let raw = fs::read_to_string(log.events_path()).expect("read event log");
        let outcomes: Vec<serde_json::Value> = raw
            .lines()
            .skip(1)
            .map(|line| serde_json::from_str(line).expect("parse event"))
            .collect();
        assert_eq!(
            outcomes,
            [
                serde_json::json!({"event": "mcp_connect", "name": "dictionary+v2", "status": "connected",
                "tool_count": 1, "auth": "none", "connect_ms": 10}),
                serde_json::json!({"event": "mcp_connect", "name": "tutor", "status": "failed",
                "error_kind": "http_status", "http_status": 405, "auth": "bearer", "connect_ms": 20}),
            ]
        );
        for secret in [
            "https://example.invalid/mcp",
            "bearer-secret",
            "custom-header-value",
            "raw-response-body",
        ] {
            assert!(!raw.contains(secret));
        }
    }

    fn sample_metadata() -> SessionMetadata {
        SessionMetadata {
            ollama_model: "qwen4:35b-a3b-dflash2-nvfp4".to_owned(),
            tts_model: "mlx-community/Qwen3-TTS-12Hz-1.7B-CustomVoice-8bit".to_owned(),
            tts_voice: "ryan".to_owned(),
            sample_rate_hz: 16_000,
        }
    }

    struct StubCaptureHalf {
        sample_rate_hz: u32,
        chunks: Vec<AudioChunk>,
        flushed_turns: Vec<TurnId>,
        last_rendered: Option<TurnId>,
        consumed: Option<u64>,
        eof: bool,
    }

    impl AudioCaptureHalf for StubCaptureHalf {
        fn capture_sample_rate_hz(&self) -> u32 {
            self.sample_rate_hz
        }

        fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError> {
            if self.chunks.is_empty() {
                self.eof = true;
                return Ok(None);
            }
            Ok(Some(self.chunks.remove(0)))
        }

        fn flush_playback(&mut self, turn_id: TurnId) -> Result<(), PortError> {
            self.flushed_turns.push(turn_id);
            Ok(())
        }

        fn last_rendered_turn_id(&self) -> Option<TurnId> {
            self.last_rendered
        }

        fn consumed_samples(&self) -> Option<u64> {
            self.consumed
        }

        fn is_capture_eof(&self) -> bool {
            self.eof
        }
    }

    #[test]
    fn utc_formatting_handles_epoch_and_leap_day() {
        assert_eq!(
            format_utc_stamp(0),
            "19700101T000000Z",
            "unix epoch formats cleanly"
        );
        // 2024-02-29T23:59:59Z = 1709251199 seconds since Unix epoch.
        assert_eq!(
            format_utc_stamp(1_709_251_199),
            "20240229T235959Z",
            "leap-day timestamp formats cleanly"
        );
    }

    #[test]
    fn session_log_create_writes_start_record_empty_wav_and_handles_collisions() {
        let dir = tempdir().expect("create tempdir");
        let fixed_time = UNIX_EPOCH + Duration::from_secs(1_709_251_199);

        let first = SessionLog::create_at(dir.path(), sample_metadata(), fixed_time)
            .expect("create first session log");
        let second = SessionLog::create_at(dir.path(), sample_metadata(), fixed_time)
            .expect("create second session log at identical timestamp");

        assert_eq!(
            first.dir().file_name().and_then(|n| n.to_str()),
            Some("20240229T235959Z"),
            "first session directory uses UTC stamp"
        );
        assert_eq!(
            second.dir().file_name().and_then(|n| n.to_str()),
            Some("20240229T235959Z-1"),
            "colliding timestamp disambiguates with -1 suffix"
        );

        let events_text =
            fs::read_to_string(first.events_path()).expect("events.jsonl readable immediately");
        let lines: Vec<&str> = events_text.lines().collect();
        assert_eq!(lines.len(), 1, "initial events.jsonl has one start line");
        let record: SessionLogRecord =
            serde_json::from_str(lines[0]).expect("session_start JSONL line parses");
        assert_eq!(
            record,
            SessionLogRecord::SessionStart {
                schema_version: SESSION_LOG_SCHEMA_VERSION,
                started_at_unix_ms: 1_709_251_199_000,
                ollama_model: "qwen4:35b-a3b-dflash2-nvfp4".to_owned(),
                tts_model: "mlx-community/Qwen3-TTS-12Hz-1.7B-CustomVoice-8bit".to_owned(),
                tts_voice: "ryan".to_owned(),
                sample_rate_hz: 16_000,
            },
            "session_start record carries full metadata"
        );

        let wav_bytes = fs::read(first.mic_wav_path()).expect("mic.wav readable immediately");
        assert_eq!(wav_bytes.len(), 44, "initial mic.wav has 44-byte header");
        let decoded = decode_wav_to_16khz_mono(first.mic_wav_path())
            .expect("initial empty mic.wav decodes cleanly");
        assert!(
            decoded.pcm_16khz_mono.is_empty(),
            "initial mic.wav has zero samples"
        );
        assert_eq!(decoded.source_sample_rate_hz, 16_000, "16 kHz header");
        assert_eq!(decoded.source_channels, 1, "mono header");
        assert_eq!(decoded.source_bits_per_sample, 16, "16-bit PCM header");

        // Fail closed when base_dir points to a regular file or sample_rate_hz is zero.
        let regular_file = dir.path().join("not_a_dir");
        fs::write(&regular_file, b"file").expect("write regular file");
        let err_file = SessionLog::create(&regular_file, sample_metadata())
            .expect_err("file base_dir must fail closed");
        assert!(
            err_file.to_string().contains("failed to prepare"),
            "descriptive base_dir error: {err_file}"
        );

        let mut bad_meta = sample_metadata();
        bad_meta.sample_rate_hz = 0;
        let err_rate = SessionLog::create(dir.path(), bad_meta)
            .expect_err("zero sample_rate_hz must fail closed");
        assert!(
            err_rate.to_string().contains("sample_rate_hz"),
            "descriptive sample_rate_hz error: {err_rate}"
        );
    }

    fn sample_turn_reports() -> (TurnReport, TurnReport) {
        let completed_report = TurnReport::from_turn(
            TurnId::new(1),
            TurnOutcome::Completed,
            TurnTimings {
                speech_start_ms: Some(100),
                vad_end_ms: Some(420),
                stt_done_ms: Some(500),
                llm_ttft_ms: Some(620),
                first_clause_ms: Some(660),
                tts_ttfa_ms: Some(780),
                dac_first_sample_ms: Some(810),
                barge_in_cutoff_ms: None,
            },
        )
        .with_texts(
            Some("What is the weather?".to_owned()),
            Some("Sunny and mild.".to_owned()),
        );
        let interrupted_report = TurnReport::from_turn(
            TurnId::new(2),
            TurnOutcome::Interrupted,
            TurnTimings {
                speech_start_ms: Some(1_000),
                vad_end_ms: Some(1_250),
                stt_done_ms: Some(1_310),
                llm_ttft_ms: Some(1_410),
                first_clause_ms: Some(1_430),
                tts_ttfa_ms: Some(1_500),
                dac_first_sample_ms: Some(1_520),
                barge_in_cutoff_ms: Some(48),
            },
        )
        .with_texts(
            Some("Tell me a long story".to_owned()),
            Some("Once upon".to_owned()),
        );
        (completed_report, interrupted_report)
    }

    #[test]
    fn session_log_observer_flushes_jsonl_records_and_forwards_to_inner() {
        let dir = tempdir().expect("create tempdir");
        let log = SessionLog::create(dir.path(), sample_metadata()).expect("create session log");
        let events_path = log.events_path().to_path_buf();
        let (events_writer, _wav_writer) = log.into_parts();

        let mut observer = SessionLogObserver::new(events_writer, VecTelemetryObserver::new());
        let turn1 = TurnId::new(1);
        for (prev, next, ts) in [
            (SessionState::Idle, SessionState::UserSpeaking, 100),
            (
                SessionState::UserSpeaking,
                SessionState::Thinking { turn_id: turn1 },
                420,
            ),
            (
                SessionState::Thinking { turn_id: turn1 },
                SessionState::Speaking { turn_id: turn1 },
                780,
            ),
            (
                SessionState::Speaking { turn_id: turn1 },
                SessionState::WaitingOnBackground { turn_id: turn1 },
                800,
            ),
            (
                SessionState::WaitingOnBackground { turn_id: turn1 },
                SessionState::Idle,
                900,
            ),
        ] {
            observer.on_transition(prev, next, ts);
        }

        let (completed_report, interrupted_report) = sample_turn_reports();
        observer.on_turn_report(&completed_report);
        observer.on_turn_report(&interrupted_report);

        // Read BEFORE dropping observer to prove every line is flushed immediately.
        let content =
            fs::read_to_string(&events_path).expect("events.jsonl readable before observer drop");
        let parsed: Vec<SessionLogRecord> = content
            .lines()
            .map(|line| serde_json::from_str(line).expect("each JSONL line parses cleanly"))
            .collect();
        assert_eq!(parsed.len(), 8, "1 start + 5 transitions + 2 turns");
        assert!(
            matches!(parsed[0], SessionLogRecord::SessionStart { .. }),
            "first line is session_start"
        );
        assert!(
            matches!(
                parsed[4],
                SessionLogRecord::Transition {
                    previous: LoggedSessionState::Speaking { turn_id: 1 },
                    next: LoggedSessionState::WaitingOnBackground { turn_id: 1 },
                    timestamp_ms: 800,
                }
            ),
            "transition line round-trips with variant fields"
        );
        assert_eq!(
            parsed[6],
            SessionLogRecord::Turn {
                report: Box::new(completed_report.clone()),
            },
            "completed turn report round-trips cleanly"
        );
        assert_eq!(
            parsed[7],
            SessionLogRecord::Turn {
                report: Box::new(interrupted_report.clone()),
            },
            "interrupted turn with barge_in_cutoff_ms round-trips cleanly"
        );
        assert!(
            content.lines().nth(6).is_some_and(|line| {
                line.contains("\"event\":\"turn\"") && line.contains("\"user_transcript\"")
            }),
            "turn line uses tagged JSON with flattened TurnReport fields"
        );

        assert_eq!(observer.write_errors(), 0, "zero write errors recorded");
        assert_eq!(
            observer.inner().transitions.len(),
            5,
            "transitions forwarded"
        );
        assert_eq!(
            observer.inner().reports,
            vec![completed_report, interrupted_report],
            "reports forwarded to inner observer"
        );
        let inner = observer.into_inner();
        assert_eq!(inner.reports.len(), 2, "into_inner preserves inner state");
    }

    #[test]
    fn pcm16_wav_writer_patches_periodically_before_drop_and_finalizes_on_drop() {
        let dir = tempdir().expect("create tempdir");
        let wav_path = dir.path().join("mic.wav");
        let mut writer = Pcm16WavWriter::create(&wav_path, 16_000).expect("create wav writer");
        assert_eq!(writer.sample_rate_hz(), 16_000, "sample rate stored");

        // Write 16,000 samples (1 second -> triggers periodic header patch) plus 512 unpatched tail samples.
        let one_sec = vec![0.25_f32; 16_000];
        let tail = vec![-0.25_f32; 512];
        writer.write_samples(&one_sec).expect("write 1s audio");
        writer.write_samples(&tail).expect("write unpatched tail");
        assert_eq!(
            writer.samples_written(),
            16_512,
            "all samples accounted for"
        );
        assert_eq!(
            writer.patched_data_bytes(),
            32_000,
            "1s boundary patched 32,000 data bytes"
        );

        // Decode BEFORE dropping writer (simulates SIGINT/Ctrl-C process exit without Drop).
        let before_drop =
            decode_wav_to_16khz_mono(&wav_path).expect("pre-drop mic.wav decodes cleanly");
        assert_eq!(
            before_drop.pcm_16khz_mono.len(),
            16_000,
            "pre-drop WAV header exposes the 1s patched payload"
        );

        // Dropping writer flushes buffered tail and patches final header to 16,512 samples.
        drop(writer);
        let after_drop =
            decode_wav_to_16khz_mono(&wav_path).expect("post-drop mic.wav decodes cleanly");
        assert_eq!(
            after_drop.pcm_16khz_mono.len(),
            16_512,
            "Drop finalizes remaining tail samples in WAV header"
        );
    }

    fn assert_sanitized_pre_drop(wav_path: &Path) {
        let pre_drop = decode_wav_to_16khz_mono(wav_path).expect("pre-drop mic.wav decodes");
        assert_eq!(
            pre_drop.pcm_16khz_mono.len(),
            16_000,
            "pre-drop WAV contains first 16,000 samples"
        );
        assert!(
            pre_drop.pcm_16khz_mono[0].abs() < 1e-4,
            "NaN sanitized to zero"
        );
        assert!(
            pre_drop.pcm_16khz_mono[1].abs() < 1e-4,
            "+inf sanitized to zero"
        );
        assert!(
            pre_drop.pcm_16khz_mono[2].abs() < 1e-4,
            "-inf sanitized to zero"
        );
        assert!(
            (pre_drop.pcm_16khz_mono[3] - 1.0_f32).abs() < 1e-3,
            "2.5 clamped to +1.0"
        );
        assert!(
            (pre_drop.pcm_16khz_mono[4] + 1.0_f32).abs() < 1e-3,
            "-2.5 clamped to -1.0"
        );
    }

    #[test]
    fn recording_capture_half_forwards_all_six_methods_and_records_sanitized_pcm() {
        let dir = tempdir().expect("create tempdir");
        let wav_path = dir.path().join("mic.wav");
        let writer = Pcm16WavWriter::create(&wav_path, 16_000).expect("create wav writer");

        let mut big_chunk = vec![0.5_f32; 16_000];
        big_chunk[0] = f32::NAN;
        big_chunk[1] = f32::INFINITY;
        big_chunk[2] = f32::NEG_INFINITY;
        big_chunk[3] = 2.5_f32;
        big_chunk[4] = -2.5_f32;

        let stub = StubCaptureHalf {
            sample_rate_hz: 16_000,
            chunks: vec![
                AudioChunk {
                    pcm: big_chunk,
                    sample_rate_hz: 16_000,
                },
                AudioChunk {
                    pcm: vec![0.25_f32; 512],
                    sample_rate_hz: 16_000,
                },
            ],
            flushed_turns: Vec::new(),
            last_rendered: Some(TurnId::new(9)),
            consumed: Some(42_000),
            eof: false,
        };

        let mut recording = RecordingCaptureHalf::new(stub, writer);
        assert_eq!(
            recording.capture_sample_rate_hz(),
            16_000,
            "forwards capture_sample_rate_hz"
        );
        assert_eq!(
            recording.last_rendered_turn_id(),
            Some(TurnId::new(9)),
            "forwards last_rendered_turn_id"
        );
        assert_eq!(
            recording.consumed_samples(),
            Some(42_000),
            "forwards consumed_samples"
        );
        assert!(!recording.is_capture_eof(), "forwards initial EOF false");

        recording
            .flush_playback(TurnId::new(9))
            .expect("forwards flush_playback");
        assert_eq!(
            recording.inner().flushed_turns,
            vec![TurnId::new(9)],
            "inner received flushed turn id"
        );

        assert!(
            recording.read_capture().expect("read chunk 1").is_some(),
            "chunk 1 returned"
        );
        assert_eq!(
            recording.writer().patched_data_bytes(),
            32_000,
            "16,000 samples triggered periodic header patch"
        );
        assert_sanitized_pre_drop(&wav_path);

        assert!(
            recording.read_capture().expect("read chunk 2").is_some(),
            "chunk 2 returned"
        );
        assert!(
            recording.read_capture().expect("read EOF").is_none(),
            "EOF returns None"
        );
        assert!(recording.is_capture_eof(), "forwards EOF true");
        assert_eq!(recording.write_errors(), 0, "zero WAV write errors");

        let _inner = recording.into_inner();
        let post_drop = decode_wav_to_16khz_mono(&wav_path).expect("post-drop mic.wav decodes");
        assert_eq!(
            post_drop.pcm_16khz_mono.len(),
            16_512,
            "post-drop WAV contains all 16,512 samples"
        );
    }
}
