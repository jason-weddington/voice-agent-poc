//! Text-to-speech worker adapters and binary framing protocol for `voice-engine`.

pub mod mlx_worker;

use std::io::{self, Read, Write};

pub use mlx_worker::{
    DEFAULT_CHATTERBOX_MODEL, DEFAULT_KOKORO_LANG_CODE, DEFAULT_KOKORO_MODEL,
    DEFAULT_KOKORO_SAMPLE_RATE_HZ, DEFAULT_KOKORO_VOICE, DEFAULT_QWEN3_0_6B_MODEL,
    DEFAULT_QWEN3_1_7B_MODEL, DEFAULT_QWEN3_LANG_CODE, DEFAULT_QWEN3_VOICE, DEFAULT_SOPRANO_MODEL,
    DEFAULT_STREAMING_INTERVAL_SECS, MlxTtsConfig, MlxTtsWorker, TtsModelPreset,
    resolve_tts_preset,
};
use serde::{Deserialize, Serialize};
use voice_core::TurnId;
use voice_core::ports::{AudioChunk, PortError};

/// Frame tag byte for little-endian `f32` PCM audio chunks.
pub const FRAME_TAG_PCM: u8 = 0x01;

/// Frame tag byte for UTF-8 JSON worker control events.
pub const FRAME_TAG_EVENT: u8 = 0x02;

/// Maximum permitted byte length of a single PCM frame payload (`16 MiB`).
pub const MAX_PCM_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

/// Maximum permitted byte length of a single JSON control event payload (`64 KiB`).
pub const MAX_EVENT_PAYLOAD_BYTES: usize = 64 * 1024;

const PCM_HEADER_BYTES: usize = 12;

/// Newline-delimited JSON commands sent to the TTS worker's stdin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum WorkerCommand {
    /// Synthesize speech audio for `text` under `turn_id`.
    Synth {
        /// Active turn identifier.
        turn_id: u64,
        /// Clause text to synthesize.
        text: String,
    },
    /// Cancel any queued or in-flight synthesis for `turn_id`.
    Cancel {
        /// Turn identifier to cancel.
        turn_id: u64,
    },
    /// Gracefully shut down the worker process.
    Shutdown,
}

/// JSON control events emitted by the TTS worker on stdout under tag [`FRAME_TAG_EVENT`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum WorkerEvent {
    /// Worker finished loading and warming up the model.
    Ready {
        /// Output PCM sample rate in hertz.
        sample_rate_hz: u32,
        /// Loaded model identifier.
        model: String,
    },
    /// Synthesis completed cleanly for `turn_id`.
    Done {
        /// Completed turn identifier.
        turn_id: u64,
    },
    /// Synthesis was cancelled for `turn_id`.
    Cancelled {
        /// Cancelled turn identifier.
        turn_id: u64,
    },
    /// Worker encountered an error during startup or synthesis.
    Error {
        /// Associated turn identifier, if applicable.
        #[serde(default)]
        turn_id: Option<u64>,
        /// Human-readable diagnostic error message.
        message: String,
    },
}

/// Decoded frame received from the TTS worker's binary stdout channel.
#[derive(Debug, Clone, PartialEq)]
pub enum WorkerFrame {
    /// Raw mono little-endian `f32` PCM audio chunk tagged with `turn_id`.
    Pcm {
        /// Turn identifier that produced this audio chunk.
        turn_id: TurnId,
        /// Decoded PCM samples and sample rate.
        chunk: AudioChunk,
    },
    /// Decoded JSON control event.
    Event(WorkerEvent),
}

/// Serializes a [`WorkerCommand`] as a single newline-terminated JSON line.
///
/// # Errors
///
/// Returns [`PortError::Failed`] if JSON serialization fails.
pub fn encode_command(command: &WorkerCommand) -> Result<Vec<u8>, PortError> {
    let mut line = serde_json::to_vec(command)
        .map_err(|err| PortError::Failed(format!("failed to serialize worker command: {err}")))?;
    line.push(b'\n');
    Ok(line)
}

/// Serializes and writes a [`WorkerCommand`] line to `writer` and flushes it.
///
/// # Errors
///
/// Returns [`PortError::Failed`] on serialization or write failure.
pub fn write_command<W: Write>(writer: &mut W, command: &WorkerCommand) -> Result<(), PortError> {
    let bytes = encode_command(command)?;
    writer
        .write_all(&bytes)
        .map_err(|err| PortError::Failed(format!("failed to write worker command: {err}")))?;
    writer
        .flush()
        .map_err(|err| PortError::Failed(format!("failed to flush worker command: {err}")))?;
    Ok(())
}

/// Encodes and writes a [`WorkerFrame`] using `[tag: u8][payload_len: u32 LE][payload]`.
///
/// # Errors
///
/// Returns [`PortError::Failed`] if frame limits are exceeded or writing fails.
pub fn write_frame<W: Write>(writer: &mut W, frame: &WorkerFrame) -> Result<(), PortError> {
    match frame {
        WorkerFrame::Pcm { turn_id, chunk } => {
            if chunk.sample_rate_hz == 0 {
                return Err(PortError::Failed(
                    "PCM frame sample_rate_hz must be non-zero".to_owned(),
                ));
            }
            let sample_bytes = chunk.pcm.len().checked_mul(4).ok_or_else(|| {
                PortError::Failed("PCM frame byte length overflowed usize".to_owned())
            })?;
            let payload_len = PCM_HEADER_BYTES.checked_add(sample_bytes).ok_or_else(|| {
                PortError::Failed("PCM frame payload length overflowed usize".to_owned())
            })?;
            if payload_len > MAX_PCM_PAYLOAD_BYTES {
                return Err(PortError::Failed(format!(
                    "PCM frame payload {payload_len} exceeds limit {MAX_PCM_PAYLOAD_BYTES}"
                )));
            }
            let payload_len_u32 = u32::try_from(payload_len).map_err(|_| {
                PortError::Failed("PCM frame payload length exceeds u32".to_owned())
            })?;

            writer
                .write_all(&[FRAME_TAG_PCM])
                .map_err(|err| PortError::Failed(format!("failed to write frame tag: {err}")))?;
            writer
                .write_all(&payload_len_u32.to_le_bytes())
                .map_err(|err| PortError::Failed(format!("failed to write frame length: {err}")))?;
            writer
                .write_all(&turn_id.get().to_le_bytes())
                .map_err(|err| PortError::Failed(format!("failed to write PCM turn_id: {err}")))?;
            writer
                .write_all(&chunk.sample_rate_hz.to_le_bytes())
                .map_err(|err| {
                    PortError::Failed(format!("failed to write PCM sample_rate_hz: {err}"))
                })?;
            for &sample in &chunk.pcm {
                writer.write_all(&sample.to_le_bytes()).map_err(|err| {
                    PortError::Failed(format!("failed to write PCM sample: {err}"))
                })?;
            }
            writer
                .flush()
                .map_err(|err| PortError::Failed(format!("failed to flush PCM frame: {err}")))?;
        }
        WorkerFrame::Event(event) => {
            let payload = serde_json::to_vec(event).map_err(|err| {
                PortError::Failed(format!("failed to serialize worker event: {err}"))
            })?;
            if payload.is_empty() || payload.len() > MAX_EVENT_PAYLOAD_BYTES {
                return Err(PortError::Failed(format!(
                    "event frame payload length {} out of bounds (1..={MAX_EVENT_PAYLOAD_BYTES})",
                    payload.len()
                )));
            }
            let payload_len_u32 = u32::try_from(payload.len()).map_err(|_| {
                PortError::Failed("event frame payload length exceeds u32".to_owned())
            })?;

            writer
                .write_all(&[FRAME_TAG_EVENT])
                .map_err(|err| PortError::Failed(format!("failed to write frame tag: {err}")))?;
            writer
                .write_all(&payload_len_u32.to_le_bytes())
                .map_err(|err| PortError::Failed(format!("failed to write frame length: {err}")))?;
            writer.write_all(&payload).map_err(|err| {
                PortError::Failed(format!("failed to write event payload: {err}"))
            })?;
            writer
                .flush()
                .map_err(|err| PortError::Failed(format!("failed to flush event frame: {err}")))?;
        }
    }
    Ok(())
}

/// Reads and decodes one length-prefixed [`WorkerFrame`], returning `Ok(None)` on clean EOF.
///
/// # Errors
///
/// Returns [`PortError::Failed`] on truncated frames, unknown frame tags, oversized payloads,
/// invalid PCM framing, or malformed event JSON.
pub fn read_frame<R: Read>(reader: &mut R) -> Result<Option<WorkerFrame>, PortError> {
    let Some(tag) = read_tag_or_eof(reader)? else {
        return Ok(None);
    };

    let mut len_bytes = [0_u8; 4];
    reader
        .read_exact(&mut len_bytes)
        .map_err(|err| PortError::Failed(format!("truncated TTS frame length header: {err}")))?;
    let payload_len_u32 = u32::from_le_bytes(len_bytes);
    let payload_len = usize::try_from(payload_len_u32)
        .map_err(|_| PortError::Failed("TTS frame length exceeds platform usize".to_owned()))?;

    match tag {
        FRAME_TAG_PCM => {
            if !(PCM_HEADER_BYTES..=MAX_PCM_PAYLOAD_BYTES).contains(&payload_len) {
                return Err(PortError::Failed(format!(
                    "invalid PCM frame payload length {payload_len} (expected {PCM_HEADER_BYTES}..={MAX_PCM_PAYLOAD_BYTES})"
                )));
            }
            let sample_bytes = payload_len.saturating_sub(PCM_HEADER_BYTES);
            if sample_bytes % 4 != 0 {
                return Err(PortError::Failed(format!(
                    "PCM frame sample payload length {sample_bytes} is not a multiple of 4"
                )));
            }

            let mut payload = vec![0_u8; payload_len];
            reader
                .read_exact(&mut payload)
                .map_err(|err| PortError::Failed(format!("truncated TTS PCM payload: {err}")))?;
            decode_pcm_payload(&payload).map(Some)
        }
        FRAME_TAG_EVENT => {
            if payload_len == 0 || payload_len > MAX_EVENT_PAYLOAD_BYTES {
                return Err(PortError::Failed(format!(
                    "invalid event frame payload length {payload_len} (expected 1..={MAX_EVENT_PAYLOAD_BYTES})"
                )));
            }

            let mut payload = vec![0_u8; payload_len];
            reader
                .read_exact(&mut payload)
                .map_err(|err| PortError::Failed(format!("truncated TTS event payload: {err}")))?;
            let event: WorkerEvent = serde_json::from_slice(&payload).map_err(|err| {
                PortError::Failed(format!("invalid JSON in TTS event frame: {err}"))
            })?;
            Ok(Some(WorkerFrame::Event(event)))
        }
        other => Err(PortError::Failed(format!(
            "unknown TTS frame tag 0x{other:02x}"
        ))),
    }
}

fn read_tag_or_eof<R: Read>(reader: &mut R) -> Result<Option<u8>, PortError> {
    let mut tag_buf = [0_u8; 1];
    loop {
        match reader.read(&mut tag_buf) {
            Ok(0) => return Ok(None),
            Ok(_) => return Ok(Some(tag_buf[0])),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => {
                return Err(PortError::Failed(format!(
                    "failed to read TTS frame tag: {err}"
                )));
            }
        }
    }
}

fn decode_pcm_payload(payload: &[u8]) -> Result<WorkerFrame, PortError> {
    let Some((turn_bytes, after_turn)) = payload.split_first_chunk::<8>() else {
        return Err(PortError::Failed(
            "PCM frame missing 8-byte turn_id header".to_owned(),
        ));
    };
    let Some((sr_bytes, sample_bytes)) = after_turn.split_first_chunk::<4>() else {
        return Err(PortError::Failed(
            "PCM frame missing 4-byte sample_rate_hz header".to_owned(),
        ));
    };

    let turn_id = TurnId::new(u64::from_le_bytes(*turn_bytes));
    let sample_rate_hz = u32::from_le_bytes(*sr_bytes);
    if sample_rate_hz == 0 {
        return Err(PortError::Failed(
            "PCM frame reported zero sample_rate_hz".to_owned(),
        ));
    }

    let (chunks, remainder) = sample_bytes.as_chunks::<4>();
    if !remainder.is_empty() {
        return Err(PortError::Failed(
            "PCM frame contains trailing unaligned sample bytes".to_owned(),
        ));
    }

    let mut pcm = Vec::with_capacity(chunks.len());
    for &word in chunks {
        pcm.push(f32::from_le_bytes(word));
    }

    Ok(WorkerFrame::Pcm {
        turn_id,
        chunk: AudioChunk {
            pcm,
            sample_rate_hz,
        },
    })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use serde_json::Value;

    use super::*;

    #[test]
    fn command_serialization_matches_worker_json_schema() {
        let mut buf = Vec::new();
        write_command(
            &mut buf,
            &WorkerCommand::Synth {
                turn_id: 9,
                text: "Hello world.".to_owned(),
            },
        )
        .expect("write synth");
        write_command(&mut buf, &WorkerCommand::Cancel { turn_id: 9 }).expect("write cancel");
        write_command(&mut buf, &WorkerCommand::Shutdown).expect("write shutdown");

        let text = String::from_utf8(buf).expect("UTF-8 commands");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "three newline-delimited commands");

        let synth: Value = serde_json::from_str(lines[0]).expect("parse synth json");
        assert_eq!(synth["cmd"], "synth", "synth cmd tag");
        assert_eq!(synth["turn_id"], 9, "synth turn_id");
        assert_eq!(synth["text"], "Hello world.", "synth text");

        let cancel: Value = serde_json::from_str(lines[1]).expect("parse cancel json");
        assert_eq!(cancel["cmd"], "cancel", "cancel cmd tag");
        assert_eq!(cancel["turn_id"], 9, "cancel turn_id");

        let shutdown: Value = serde_json::from_str(lines[2]).expect("parse shutdown json");
        assert_eq!(shutdown["cmd"], "shutdown", "shutdown cmd tag");
    }

    #[test]
    fn pcm_and_event_frames_round_trip_and_eof_returns_none() {
        let mut wire = Vec::new();
        let ready = WorkerFrame::Event(WorkerEvent::Ready {
            sample_rate_hz: 24_000,
            model: DEFAULT_KOKORO_MODEL.to_owned(),
        });
        let pcm = WorkerFrame::Pcm {
            turn_id: TurnId::new(12),
            chunk: AudioChunk {
                pcm: vec![0.0, 0.25, -0.5, 0.75],
                sample_rate_hz: 24_000,
            },
        };
        let done = WorkerFrame::Event(WorkerEvent::Done { turn_id: 12 });
        let cancelled = WorkerFrame::Event(WorkerEvent::Cancelled { turn_id: 13 });
        let error = WorkerFrame::Event(WorkerEvent::Error {
            turn_id: Some(14),
            message: "boom".to_owned(),
        });

        write_frame(&mut wire, &ready).expect("write ready");
        write_frame(&mut wire, &pcm).expect("write pcm");
        write_frame(&mut wire, &done).expect("write done");
        write_frame(&mut wire, &cancelled).expect("write cancelled");
        write_frame(&mut wire, &error).expect("write error");

        let mut cursor = Cursor::new(wire);
        assert_eq!(
            read_frame(&mut cursor).expect("read ready"),
            Some(ready),
            "ready round-trips"
        );
        assert_eq!(
            read_frame(&mut cursor).expect("read pcm"),
            Some(pcm),
            "pcm round-trips"
        );
        assert_eq!(
            read_frame(&mut cursor).expect("read done"),
            Some(done),
            "done round-trips"
        );
        assert_eq!(
            read_frame(&mut cursor).expect("read cancelled"),
            Some(cancelled),
            "cancelled round-trips"
        );
        assert_eq!(
            read_frame(&mut cursor).expect("read error"),
            Some(error),
            "error round-trips"
        );
        assert_eq!(
            read_frame(&mut cursor).expect("clean EOF succeeds"),
            None,
            "clean EOF returns None"
        );
    }

    #[test]
    fn malformed_and_oversized_frames_fail_without_allocating_or_panicking() {
        // Unknown tag
        let unknown = [0x99_u8, 0, 0, 0, 0];
        assert!(
            matches!(
                read_frame(&mut Cursor::new(&unknown)),
                Err(PortError::Failed(ref msg)) if msg.contains("unknown TTS frame tag")
            ),
            "unknown frame tag fails"
        );

        // Oversized PCM claim (should reject before allocation)
        let mut oversized_pcm = vec![FRAME_TAG_PCM];
        oversized_pcm.extend_from_slice(&(u32::MAX).to_le_bytes());
        assert!(
            matches!(
                read_frame(&mut Cursor::new(&oversized_pcm)),
                Err(PortError::Failed(ref msg)) if msg.contains("invalid PCM frame payload length")
            ),
            "oversized PCM length fails before allocating"
        );

        // Oversized event claim
        let mut oversized_ev = vec![FRAME_TAG_EVENT];
        oversized_ev.extend_from_slice(&100_000_u32.to_le_bytes());
        assert!(
            matches!(
                read_frame(&mut Cursor::new(&oversized_ev)),
                Err(PortError::Failed(ref msg)) if msg.contains("invalid event frame payload length")
            ),
            "oversized event length fails before allocating"
        );

        // Unaligned PCM byte length (13 bytes = 12 header + 1 trailing byte)
        let mut unaligned = vec![FRAME_TAG_PCM];
        unaligned.extend_from_slice(&13_u32.to_le_bytes());
        unaligned.extend_from_slice(&[0_u8; 13]);
        assert!(
            matches!(
                read_frame(&mut Cursor::new(&unaligned)),
                Err(PortError::Failed(ref msg)) if msg.contains("not a multiple of 4")
            ),
            "unaligned PCM payload fails"
        );

        // Zero sample rate in PCM frame
        let mut zero_sr = vec![FRAME_TAG_PCM];
        zero_sr.extend_from_slice(&16_u32.to_le_bytes());
        zero_sr.extend_from_slice(&1_u64.to_le_bytes());
        zero_sr.extend_from_slice(&0_u32.to_le_bytes());
        zero_sr.extend_from_slice(&0.5_f32.to_le_bytes());
        assert!(
            matches!(
                read_frame(&mut Cursor::new(&zero_sr)),
                Err(PortError::Failed(ref msg)) if msg.contains("zero sample_rate_hz")
            ),
            "zero sample_rate_hz fails"
        );

        // Truncated header / payload and invalid event JSON
        let truncated_hdr = [FRAME_TAG_PCM, 12, 0];
        assert!(
            matches!(
                read_frame(&mut Cursor::new(&truncated_hdr)),
                Err(PortError::Failed(_))
            ),
            "truncated header fails"
        );

        let mut bad_json = vec![FRAME_TAG_EVENT];
        bad_json.extend_from_slice(&3_u32.to_le_bytes());
        bad_json.extend_from_slice(b"{{{");
        assert!(
            matches!(
                read_frame(&mut Cursor::new(&bad_json)),
                Err(PortError::Failed(ref msg)) if msg.contains("invalid JSON")
            ),
            "invalid JSON event fails"
        );
    }
}
