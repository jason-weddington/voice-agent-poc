//! Structured per-turn latency telemetry, human/JSON formatting, and observer sinks.

use std::fmt::{self, Write as _};
use std::io::Write;
use std::sync::mpsc::Sender;

use serde::{Deserialize, Serialize};
use voice_core::ports::PortError;
use voice_core::{SessionState, TurnId, TurnOutcome, TurnTimings};

use crate::TransitionRecord;

/// Outcome of a concluded conversational turn for structured telemetry reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnReportOutcome {
    /// Assistant response and audio playback finished cleanly.
    Completed,
    /// User barged in and preempted the active turn.
    Interrupted,
    /// Runtime adapter reported an unrecoverable turn failure.
    Failed,
    /// ASR produced an empty or whitespace-only transcript.
    EmptyTranscript,
}

impl From<TurnOutcome> for TurnReportOutcome {
    fn from(outcome: TurnOutcome) -> Self {
        match outcome {
            TurnOutcome::Completed => Self::Completed,
            TurnOutcome::Interrupted => Self::Interrupted,
            TurnOutcome::Failed => Self::Failed,
            TurnOutcome::EmptyTranscript => Self::EmptyTranscript,
        }
    }
}

impl fmt::Display for TurnReportOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Completed => f.write_str("completed"),
            Self::Interrupted => f.write_str("interrupted"),
            Self::Failed => f.write_str("failed"),
            Self::EmptyTranscript => f.write_str("empty_transcript"),
        }
    }
}

/// Output formatting mode for telemetry lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelemetryFormat {
    /// Concise single-line human-readable summary.
    Human,
    /// Single-line JSON object (`serde_json`) per turn.
    JsonLines,
}

/// Structured per-turn timestamp and latency breakdown emitted when a turn concludes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnReport {
    /// Monotonic numeric turn identifier.
    pub turn_id: u64,
    /// Final turn outcome.
    pub outcome: TurnReportOutcome,
    /// Timestamp of the first voiced frame in the turn's speech onset (ms).
    pub speech_start_ms: Option<u64>,
    /// Timestamp when silence hysteresis committed the user utterance (ms).
    pub vad_end_ms: Option<u64>,
    /// Timestamp when ASR delivered the user transcript (ms).
    pub stt_done_ms: Option<u64>,
    /// Timestamp when the LLM emitted its first text delta (ms).
    pub llm_ttft_ms: Option<u64>,
    /// Timestamp when the first spoken clause was emitted for TTS (ms).
    pub first_clause_ms: Option<u64>,
    /// Timestamp when TTS emitted its first synthesized audio chunk (ms).
    pub tts_ttfa_ms: Option<u64>,
    /// Timestamp when the DAC rendered the first spoken sample (ms).
    pub dac_first_sample_ms: Option<u64>,
    /// Derived end-of-speech to DAC first-sample latency (`dac_first_sample_ms - vad_end_ms`).
    pub mouth_to_ear_ms: Option<u64>,
    /// Derived ASR latency (`stt_done_ms - vad_end_ms`).
    pub stt_latency_ms: Option<u64>,
    /// Derived LLM time-to-first-token (`llm_ttft_ms - stt_done_ms`).
    pub llm_ttft_latency_ms: Option<u64>,
    /// Derived first-clause latency (`first_clause_ms - stt_done_ms`).
    pub first_clause_latency_ms: Option<u64>,
    /// Derived TTS time-to-first-audio (`tts_ttfa_ms - first_clause_ms`).
    pub tts_ttfa_latency_ms: Option<u64>,
    /// Derived DAC queuing/render latency (`dac_first_sample_ms - tts_ttfa_ms`).
    pub dac_queue_latency_ms: Option<u64>,
    /// Elapsed milliseconds from first barge-in voiced frame to barge-in confirmation.
    pub barge_in_cutoff_ms: Option<u64>,
    /// Optional recognized user transcript for diagnostics.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_transcript: Option<String>,
    /// Optional accumulated assistant response text for diagnostics.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assistant_text: Option<String>,
}

const fn checked_delta(start: Option<u64>, end: Option<u64>) -> Option<u64> {
    match (start, end) {
        (Some(s), Some(e)) => e.checked_sub(s),
        _ => None,
    }
}

fn push_opt_ms(out: &mut String, label: &str, value: Option<u64>) {
    match value {
        Some(ms) => {
            let _res: fmt::Result = write!(out, " {label}={ms}ms");
        }
        None => {
            let _res: fmt::Result = write!(out, " {label}=n/a");
        }
    }
}

impl TurnReport {
    /// Builds a [`TurnReport`] from a [`TurnId`], [`TurnOutcome`], and [`TurnTimings`].
    #[must_use]
    pub const fn from_turn(turn_id: TurnId, outcome: TurnOutcome, timings: TurnTimings) -> Self {
        let outcome = match outcome {
            TurnOutcome::Completed => TurnReportOutcome::Completed,
            TurnOutcome::Interrupted => TurnReportOutcome::Interrupted,
            TurnOutcome::Failed => TurnReportOutcome::Failed,
            TurnOutcome::EmptyTranscript => TurnReportOutcome::EmptyTranscript,
        };
        Self {
            turn_id: turn_id.get(),
            outcome,
            speech_start_ms: timings.speech_start_ms,
            vad_end_ms: timings.vad_end_ms,
            stt_done_ms: timings.stt_done_ms,
            llm_ttft_ms: timings.llm_ttft_ms,
            first_clause_ms: timings.first_clause_ms,
            tts_ttfa_ms: timings.tts_ttfa_ms,
            dac_first_sample_ms: timings.dac_first_sample_ms,
            mouth_to_ear_ms: timings.mouth_to_ear_ms(),
            stt_latency_ms: timings.stt_latency_ms(),
            llm_ttft_latency_ms: timings.llm_ttft_latency_ms(),
            first_clause_latency_ms: timings.first_clause_latency_ms(),
            tts_ttfa_latency_ms: timings.tts_ttfa_latency_ms(),
            dac_queue_latency_ms: checked_delta(timings.tts_ttfa_ms, timings.dac_first_sample_ms),
            barge_in_cutoff_ms: timings.barge_in_cutoff_ms,
            user_transcript: None,
            assistant_text: None,
        }
    }

    /// Attaches optional user transcript and assistant response text to this report.
    #[must_use]
    pub fn with_texts(
        mut self,
        user_transcript: Option<String>,
        assistant_text: Option<String>,
    ) -> Self {
        self.user_transcript = user_transcript;
        self.assistant_text = assistant_text;
        self
    }

    /// Formats a concise single-line human-readable latency summary.
    #[must_use]
    pub fn format_human(&self) -> String {
        let mut out = format!("turn={} outcome={}", self.turn_id, self.outcome);
        push_opt_ms(&mut out, "mouth_to_ear", self.mouth_to_ear_ms);
        push_opt_ms(&mut out, "stt", self.stt_latency_ms);
        push_opt_ms(&mut out, "llm_ttft", self.llm_ttft_latency_ms);
        push_opt_ms(&mut out, "first_clause", self.first_clause_latency_ms);
        push_opt_ms(&mut out, "tts_ttfa", self.tts_ttfa_latency_ms);
        push_opt_ms(&mut out, "dac_queue", self.dac_queue_latency_ms);
        if let Some(cutoff_ms) = self.barge_in_cutoff_ms {
            let _res: fmt::Result = write!(out, " barge_in_cutoff={cutoff_ms}ms");
        }
        let _res: fmt::Result = write!(out, " [ts:");
        push_opt_ms(&mut out, "speech_start", self.speech_start_ms);
        push_opt_ms(&mut out, "vad_end", self.vad_end_ms);
        push_opt_ms(&mut out, "stt_done", self.stt_done_ms);
        push_opt_ms(&mut out, "llm_ttft", self.llm_ttft_ms);
        push_opt_ms(&mut out, "first_clause", self.first_clause_ms);
        push_opt_ms(&mut out, "tts_ttfa", self.tts_ttfa_ms);
        push_opt_ms(&mut out, "dac_first", self.dac_first_sample_ms);
        out.push(']');
        out
    }

    /// Serializes this report as a single JSON line (without trailing newline).
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if JSON serialization fails.
    pub fn to_json_line(&self) -> Result<String, PortError> {
        serde_json::to_string(self)
            .map_err(|err| PortError::Failed(format!("failed to serialize TurnReport JSON: {err}")))
    }

    /// Formats this report according to `format`.
    ///
    /// # Errors
    ///
    /// Propagates JSON serialization failure when `format` is [`TelemetryFormat::JsonLines`].
    pub fn format_with(&self, format: TelemetryFormat) -> Result<String, PortError> {
        match format {
            TelemetryFormat::Human => Ok(self.format_human()),
            TelemetryFormat::JsonLines => self.to_json_line(),
        }
    }
}

/// A phrase the voice has started to say: one clause as sent to speech synthesis.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HeardPhrase {
    /// Turn that is speaking the phrase.
    pub turn_id: TurnId,
    /// Text as the language model wrote it, before pronunciation rewrites.
    pub text: String,
    /// `true` when the phrase begins a new sentence.
    pub starts_sentence: bool,
}

/// A timed word in the most recently reported phrase.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HeardWord {
    /// The turn that owns the phrase.
    pub turn_id: TurnId,
    /// UTF-8 byte range in [`HeardPhrase::text`].
    pub range: std::ops::Range<usize>,
}

/// Observer invoked on the `VoiceEngine` coordinator thread for state transitions, heard phrases and concluded turns.
pub trait TelemetryObserver: Send {
    /// Records a concluded turn report.
    fn on_turn_report(&mut self, report: &TurnReport);

    /// Records a [`voice_core::Session`] state transition.
    fn on_transition(&mut self, _previous: SessionState, _next: SessionState, _timestamp_ms: u64) {}

    /// Records that a phrase's first audio sample reached the output device.
    fn on_phrase_heard(&mut self, _phrase: &HeardPhrase) {}

    /// Called as playback reaches a timed word in the current phrase.
    fn on_word_heard(&mut self, _word: &HeardWord) {}
}

/// No-op [`TelemetryObserver`] discarding all reports and transitions.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopTelemetryObserver;

impl TelemetryObserver for NoopTelemetryObserver {
    fn on_turn_report(&mut self, _report: &TurnReport) {}
}

/// In-memory [`TelemetryObserver`] capturing all turn reports and state transitions.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VecTelemetryObserver {
    /// Captured per-turn reports in arrival order.
    pub reports: Vec<TurnReport>,
    /// Captured state transitions in arrival order.
    pub transitions: Vec<TransitionRecord>,
}

impl VecTelemetryObserver {
    /// Creates an empty observer.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            reports: Vec::new(),
            transitions: Vec::new(),
        }
    }
}

impl TelemetryObserver for VecTelemetryObserver {
    fn on_turn_report(&mut self, report: &TurnReport) {
        self.reports.push(report.clone());
    }

    fn on_transition(&mut self, previous: SessionState, next: SessionState, timestamp_ms: u64) {
        self.transitions.push(TransitionRecord {
            previous,
            next,
            timestamp_ms,
        });
    }
}

/// [`TelemetryObserver`] forwarding each [`TurnReport`] over an `mpsc` channel.
#[derive(Debug, Clone)]
pub struct ChannelTelemetryObserver {
    tx: Sender<TurnReport>,
}

impl ChannelTelemetryObserver {
    /// Creates a channel observer sending reports to `tx`.
    #[must_use]
    pub const fn new(tx: Sender<TurnReport>) -> Self {
        Self { tx }
    }
}

impl TelemetryObserver for ChannelTelemetryObserver {
    fn on_turn_report(&mut self, report: &TurnReport) {
        drop(self.tx.send(report.clone()));
    }
}

/// [`TelemetryObserver`] formatting and flushing each [`TurnReport`] to a `Write` sink.
#[derive(Debug)]
pub struct WriteTelemetryObserver<W: Write + Send> {
    writer: W,
    format: TelemetryFormat,
}

impl<W: Write + Send> WriteTelemetryObserver<W> {
    /// Creates an observer writing formatted lines to `writer`.
    #[must_use]
    pub const fn new(writer: W, format: TelemetryFormat) -> Self {
        Self { writer, format }
    }

    /// Consumes the observer and returns the underlying writer.
    #[must_use]
    pub fn into_inner(self) -> W {
        self.writer
    }
}

impl<W: Write + Send> TelemetryObserver for WriteTelemetryObserver<W> {
    fn on_turn_report(&mut self, report: &TurnReport) {
        if let Ok(line) = report.format_with(self.format) {
            drop(writeln!(self.writer, "{line}"));
            drop(self.writer.flush());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_timings() -> TurnTimings {
        TurnTimings {
            speech_start_ms: Some(100),
            vad_end_ms: Some(420),
            stt_done_ms: Some(500),
            llm_ttft_ms: Some(650),
            first_clause_ms: Some(690),
            tts_ttfa_ms: Some(780),
            dac_first_sample_ms: Some(810),
            barge_in_cutoff_ms: None,
        }
    }

    #[test]
    fn completed_turn_report_derives_all_stage_latencies_and_formats() {
        let report =
            TurnReport::from_turn(TurnId::new(3), TurnOutcome::Completed, sample_timings())
                .with_texts(Some("hello".to_owned()), Some("hi there".to_owned()));

        assert_eq!(report.turn_id, 3, "turn_id matches");
        assert_eq!(report.outcome, TurnReportOutcome::Completed, "outcome");
        assert_eq!(report.mouth_to_ear_ms, Some(390), "810 - 420 = 390");
        assert_eq!(report.stt_latency_ms, Some(80), "500 - 420 = 80");
        assert_eq!(report.llm_ttft_latency_ms, Some(150), "650 - 500 = 150");
        assert_eq!(report.first_clause_latency_ms, Some(190), "690 - 500 = 190");
        assert_eq!(report.tts_ttfa_latency_ms, Some(90), "780 - 690 = 90");
        assert_eq!(report.dac_queue_latency_ms, Some(30), "810 - 780 = 30");
        assert_eq!(report.barge_in_cutoff_ms, None, "no barge-in cutoff");

        let human = report.format_human();
        assert!(human.contains("turn=3"), "human includes turn id");
        assert!(
            human.contains("outcome=completed"),
            "human includes outcome"
        );
        assert!(
            human.contains("mouth_to_ear=390ms"),
            "human includes mouth_to_ear"
        );
        assert!(
            human.contains("dac_first=810ms"),
            "human includes dac_first timestamp"
        );
        assert!(
            !human.contains("barge_in_cutoff="),
            "human omits barge_in_cutoff when None"
        );

        let json = report.to_json_line().expect("json serializes");
        let parsed: TurnReport = serde_json::from_str(&json).expect("json deserializes");
        assert_eq!(parsed, report, "JSON round-trip preserves full TurnReport");
    }

    #[test]
    fn interrupted_turn_includes_barge_in_cutoff_and_handles_missing_and_inverted_deltas() {
        let interrupted = TurnTimings {
            speech_start_ms: Some(1_000),
            vad_end_ms: Some(1_300),
            stt_done_ms: Some(1_250), // inverted relative to vad_end_ms -> None
            llm_ttft_ms: None,
            first_clause_ms: None,
            tts_ttfa_ms: None,
            dac_first_sample_ms: None,
            barge_in_cutoff_ms: Some(64),
        };
        let report = TurnReport::from_turn(TurnId::new(7), TurnOutcome::Interrupted, interrupted);

        assert_eq!(report.outcome, TurnReportOutcome::Interrupted, "outcome");
        assert_eq!(report.stt_latency_ms, None, "inverted delta is None");
        assert_eq!(report.mouth_to_ear_ms, None, "missing DAC delta is None");
        assert_eq!(report.dac_queue_latency_ms, None, "missing queue delta");
        assert_eq!(report.barge_in_cutoff_ms, Some(64), "barge-in cutoff kept");

        let human = report.format_human();
        assert!(
            human.contains("barge_in_cutoff=64ms"),
            "human includes barge_in_cutoff when present"
        );
        assert!(
            human.contains("mouth_to_ear=n/a"),
            "human prints n/a for missing latencies"
        );
        let json = report.to_json_line().expect("json serializes");
        assert!(
            !json.contains("user_transcript"),
            "None optional texts are skipped in JSON"
        );
    }

    #[test]
    fn write_and_vec_observers_emit_expected_lines() {
        let report =
            TurnReport::from_turn(TurnId::new(1), TurnOutcome::Completed, sample_timings());

        let mut vec_obs = VecTelemetryObserver::new();
        vec_obs.on_transition(SessionState::Idle, SessionState::UserSpeaking, 50);
        vec_obs.on_turn_report(&report);
        assert_eq!(vec_obs.reports.len(), 1, "one report captured");
        assert_eq!(vec_obs.transitions.len(), 1, "one transition captured");

        let mut json_obs =
            WriteTelemetryObserver::new(Vec::<u8>::new(), TelemetryFormat::JsonLines);
        json_obs.on_turn_report(&report);
        let json_out = String::from_utf8(json_obs.into_inner()).expect("utf-8 json output");
        assert_eq!(json_out.lines().count(), 1, "single JSON line emitted");
        let parsed: TurnReport =
            serde_json::from_str(json_out.trim()).expect("written JSON line parses");
        assert_eq!(parsed.turn_id, 1, "turn_id matches");

        let mut human_obs = WriteTelemetryObserver::new(Vec::<u8>::new(), TelemetryFormat::Human);
        human_obs.on_turn_report(&report);
        let human_out = String::from_utf8(human_obs.into_inner()).expect("utf-8 human output");
        assert!(
            human_out.contains("mouth_to_ear=390ms"),
            "human observer writes mouth_to_ear"
        );
    }
}
