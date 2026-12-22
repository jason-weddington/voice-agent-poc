//! Parallel local vamp generator, tool-grounded status beats, and ordered delta buffer.
//!
//! Keeps short local spoken openers and tool-status beats strictly separated from canonical
//! frontier text so callers never persist vamp utterances into `SqliteRunStore` history.

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use voice_core::ports::PortError;
use voice_core::{Language, ResponderEvent};

use super::ollama::{DEFAULT_KEEP_ALIVE, DEFAULT_OLLAMA_BASE_URL, DEFAULT_OLLAMA_MODEL};
use super::reply_language::with_reply_language;

/// Default latency threshold in `--frontier-mode always` before triggering a neutral local vamp.
pub const DEFAULT_VAMP_DELAY: Duration = Duration::from_millis(900);

/// Default maximum token budget (`options.num_predict`) for each local vamp utterance.
pub const DEFAULT_MAX_VAMP_TOKENS: u32 = 35;

/// Default wall-clock timeout enforced on each local vamp generation call.
pub const DEFAULT_VAMP_TIMEOUT: Duration = Duration::from_secs(3);

/// Turn-level instruction appended to escalated frontier prompts after a spoken opener.
pub const FRONTIER_AFTER_VAMP_INSTRUCTION: &str = "A brief spoken opener was already delivered to the user. Skip greetings, pleasantries, and preambles such as \"Sure, let me check\" or \"I can look into that\". Jump straight into the substantive answer in concise, natural spoken sentences.";

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const VAMP_CANCEL_JOIN_TIMEOUT: Duration = Duration::from_millis(200);
const MAX_NDJSON_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;
const MAX_PROMPT_CONTEXT_CHARS: usize = 240;

const NEUTRAL_OPENER_SYSTEM_PROMPT: &str = "You generate one brief, neutral spoken acknowledgment for a voice assistant while a deeper answer is loading. Reply with exactly one short natural sentence suitable for text-to-speech. Never use markdown, lists, emojis, or quotes. Never guess, invent, or mention filenames, script names, tool names, or answers.";

const TOOL_STATUS_BEAT_SYSTEM_PROMPT: &str = "You generate one brief spoken status update for a voice assistant describing the tool currently running. Reply with exactly one short natural sentence suitable for text-to-speech. Never use markdown, lists, emojis, or quotes. Stick strictly to the provided tool name and summary; never guess or invent filenames, script names, or answers.";

/// Timing and token-budget configuration for local vamp generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VampConfig {
    /// Delay in [`VampTriggerMode::LatencyGated`] before launching a neutral opener vamp.
    pub vamp_delay: Duration,
    /// Maximum tokens requested via `options.num_predict` for each vamp utterance.
    pub max_vamp_tokens: u32,
    /// Maximum wall-clock duration allowed for a single vamp generation call.
    pub vamp_timeout: Duration,
}

impl Default for VampConfig {
    fn default() -> Self {
        Self {
            vamp_delay: DEFAULT_VAMP_DELAY,
            max_vamp_tokens: DEFAULT_MAX_VAMP_TOKENS,
            vamp_timeout: DEFAULT_VAMP_TIMEOUT,
        }
    }
}

impl VampConfig {
    /// Validates that delay, token budget, and timeout are all strictly non-zero.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if `vamp_delay`, `max_vamp_tokens`, or `vamp_timeout` is zero.
    pub fn validate(&self) -> Result<(), PortError> {
        if self.vamp_delay.is_zero() {
            return Err(PortError::Failed(
                "VampConfig vamp_delay must be non-zero".to_owned(),
            ));
        }
        if self.max_vamp_tokens == 0 {
            return Err(PortError::Failed(
                "VampConfig max_vamp_tokens must be non-zero".to_owned(),
            ));
        }
        if self.vamp_timeout.is_zero() {
            return Err(PortError::Failed(
                "VampConfig vamp_timeout must be non-zero".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Kind of short local spoken filler or status beat requested from a [`VampGenerator`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VampPromptKind {
    /// Tool-less neutral opener delivered while an escalated frontier turn starts.
    NeutralOpener {
        /// Latest transcribed user utterance.
        user_utterance: String,
    },
    /// Tool-grounded spoken status beat emitted when frontier invokes a tool.
    ToolStatusBeat {
        /// Name of the invoked tool.
        tool_name: String,
        /// Optional concise summary of the tool call arguments or purpose.
        tool_summary: Option<String>,
    },
}

/// Rendered `(system, user)` prompt pair for a local vamp generation request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VampPrompt {
    /// System prompt constraining length, tone, and anti-hallucination rules.
    pub system: String,
    /// User prompt describing the opener or active tool call.
    pub user: String,
}

impl VampPromptKind {
    /// Deterministically renders this vamp kind into a `(system, user)` [`VampPrompt`].
    #[must_use]
    pub fn build_prompt(&self) -> VampPrompt {
        build_vamp_prompt(self)
    }
}

/// Deterministically renders a [`VampPromptKind`] into a [`VampPrompt`].
#[must_use]
pub fn build_vamp_prompt(kind: &VampPromptKind) -> VampPrompt {
    match kind {
        VampPromptKind::NeutralOpener { user_utterance } => {
            build_neutral_opener_prompt(user_utterance)
        }
        VampPromptKind::ToolStatusBeat {
            tool_name,
            tool_summary,
        } => build_tool_status_beat_prompt(tool_name, tool_summary.as_deref()),
    }
}

/// Builds a deterministic prompt for a neutral one-sentence opener vamp.
#[must_use]
pub fn build_neutral_opener_prompt(user_utterance: &str) -> VampPrompt {
    let cleaned = truncate_prompt_context(user_utterance);
    let user = if cleaned.is_empty() {
        "Give a brief neutral acknowledgment that you are looking into the request.".to_owned()
    } else {
        format!(
            "The user just asked: \"{cleaned}\"\nGive a brief neutral acknowledgment without guessing any answer, filename, or script name."
        )
    };
    VampPrompt {
        system: NEUTRAL_OPENER_SYSTEM_PROMPT.to_owned(),
        user,
    }
}

/// Builds a deterministic prompt for a tool-grounded one-sentence status beat.
#[must_use]
pub fn build_tool_status_beat_prompt(tool_name: &str, tool_summary: Option<&str>) -> VampPrompt {
    let cleaned_name = truncate_prompt_context(tool_name);
    let effective_name = if cleaned_name.is_empty() {
        "the requested tool"
    } else {
        cleaned_name.as_str()
    };
    let cleaned_summary = tool_summary
        .map(truncate_prompt_context)
        .filter(|s| !s.is_empty());

    let user = match cleaned_summary {
        Some(summary) => format!(
            "Tool running: {effective_name}\nSummary: {summary}\nGive one brief spoken status sentence describing this step without guessing results, filenames, or script names not stated above."
        ),
        None => format!(
            "Tool running: {effective_name}\nGive one brief spoken status sentence saying you are running this tool without guessing results, filenames, or script names not stated above."
        ),
    };
    VampPrompt {
        system: TOOL_STATUS_BEAT_SYSTEM_PROMPT.to_owned(),
        user,
    }
}

fn truncate_prompt_context(raw: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed
        .chars()
        .take(MAX_PROMPT_CONTEXT_CHARS)
        .collect::<String>()
}

/// Segment classification tracked by [`OrderedDeltaBuffer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VampSegmentKind {
    /// Initial neutral opener racing against frontier first token.
    InitialNeutral,
    /// Follow-up status beat triggered by a frontier tool call.
    ToolStatusBeat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveVampSegment {
    kind: VampSegmentKind,
    emitted_any: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum BufferLifecycle {
    #[default]
    Active,
    Completed,
    Cancelled,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum FrontierProgress {
    #[default]
    Silent,
    BeforeBoundary,
    SinceBoundary,
}

/// Orders interleaved local vamp and frontier text deltas without clause mixing.
///
/// While a local vamp segment is actively speaking, frontier `TextDelta` chunks are
/// buffered in FIFO order and flushed immediately after `ResponderEvent::SegmentDone`.
#[derive(Debug, Default)]
pub struct OrderedDeltaBuffer {
    active_vamp: Option<ActiveVampSegment>,
    buffered_frontier_deltas: VecDeque<String>,
    deferred_turn_complete: bool,
    frontier_progress: FrontierProgress,
    initial_vamp_suppressed: bool,
    lifecycle: BufferLifecycle,
}

impl OrderedDeltaBuffer {
    /// Creates an empty [`OrderedDeltaBuffer`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            active_vamp: None,
            buffered_frontier_deltas: VecDeque::new(),
            deferred_turn_complete: false,
            frontier_progress: FrontierProgress::Silent,
            initial_vamp_suppressed: false,
            lifecycle: BufferLifecycle::Active,
        }
    }

    /// Returns `true` when a vamp segment is armed or currently speaking.
    #[must_use]
    pub const fn is_vamp_active(&self) -> bool {
        self.active_vamp.is_some()
    }

    /// Returns `true` when an active vamp segment has already emitted at least one delta.
    #[must_use]
    pub fn is_vamp_speaking(&self) -> bool {
        self.active_vamp.is_some_and(|segment| segment.emitted_any)
    }

    /// Returns `true` if the initial neutral opener vamp was suppressed by fast frontier output.
    #[must_use]
    pub const fn is_initial_vamp_suppressed(&self) -> bool {
        self.initial_vamp_suppressed
    }

    /// Returns the number of frontier deltas currently buffered behind an active vamp.
    #[must_use]
    pub fn buffered_delta_count(&self) -> usize {
        self.buffered_frontier_deltas.len()
    }

    /// Returns `true` when `TurnComplete` is waiting for the active vamp segment to finish.
    #[must_use]
    pub const fn has_deferred_turn_complete(&self) -> bool {
        self.deferred_turn_complete
    }

    /// Returns `true` if [`Self::cancel`] has been called.
    #[must_use]
    pub const fn is_cancelled(&self) -> bool {
        matches!(self.lifecycle, BufferLifecycle::Cancelled)
    }

    /// Returns `true` if `ResponderEvent::TurnComplete` has already been emitted.
    #[must_use]
    pub const fn is_completed(&self) -> bool {
        matches!(self.lifecycle, BufferLifecycle::Completed)
    }

    /// Begins a new local vamp segment of `kind`.
    ///
    /// Flushes any previously active vamp segment (emitting `SegmentDone`, buffered frontier
    /// deltas in FIFO order, and any deferred `TurnComplete`) before arming the next segment.
    /// Suppresses [`VampSegmentKind::InitialNeutral`] if frontier text was already emitted.
    /// Emits [`ResponderEvent::SegmentDone`] before starting a [`VampSegmentKind::ToolStatusBeat`]
    /// when frontier text was emitted since the previous segment boundary.
    pub fn begin_vamp(&mut self, kind: VampSegmentKind) -> Vec<ResponderEvent> {
        if self.lifecycle != BufferLifecycle::Active {
            return Vec::new();
        }

        let mut out = Vec::new();
        if self.active_vamp.is_some() {
            out.extend(self.finish_vamp());
            if self.lifecycle != BufferLifecycle::Active {
                return out;
            }
        }

        match kind {
            VampSegmentKind::InitialNeutral => {
                if self.frontier_progress != FrontierProgress::Silent {
                    self.initial_vamp_suppressed = true;
                    return out;
                }
                self.active_vamp = Some(ActiveVampSegment {
                    kind,
                    emitted_any: false,
                });
            }
            VampSegmentKind::ToolStatusBeat => {
                if self.frontier_progress == FrontierProgress::SinceBoundary {
                    out.push(ResponderEvent::SegmentDone);
                    self.frontier_progress = FrontierProgress::BeforeBoundary;
                }
                self.active_vamp = Some(ActiveVampSegment {
                    kind,
                    emitted_any: false,
                });
            }
        }
        out
    }

    /// Emits a local vamp text delta if a vamp segment is currently active.
    pub fn push_vamp_delta(&mut self, delta: String) -> Vec<ResponderEvent> {
        if self.lifecycle != BufferLifecycle::Active || delta.is_empty() {
            return Vec::new();
        }
        let Some(active) = self.active_vamp.as_mut() else {
            return Vec::new();
        };
        active.emitted_any = true;
        vec![ResponderEvent::TextDelta(delta)]
    }

    /// Emits or buffers a frontier text delta depending on whether a local vamp is speaking.
    ///
    /// If a vamp segment is armed but has not yet emitted any text, it is suppressed and the
    /// frontier delta is emitted immediately.
    pub fn push_frontier_delta(&mut self, delta: String) -> Vec<ResponderEvent> {
        if self.lifecycle != BufferLifecycle::Active || delta.is_empty() {
            return Vec::new();
        }

        match self.active_vamp {
            None => {
                self.frontier_progress = FrontierProgress::SinceBoundary;
                vec![ResponderEvent::TextDelta(delta)]
            }
            Some(ActiveVampSegment {
                kind,
                emitted_any: false,
            }) => {
                self.active_vamp = None;
                if kind == VampSegmentKind::InitialNeutral {
                    self.initial_vamp_suppressed = true;
                }
                self.frontier_progress = FrontierProgress::SinceBoundary;
                vec![ResponderEvent::TextDelta(delta)]
            }
            Some(ActiveVampSegment {
                emitted_any: true, ..
            }) => {
                self.buffered_frontier_deltas.push_back(delta);
                Vec::new()
            }
        }
    }

    /// Closes the active vamp segment, emits `SegmentDone` if it spoke, flushes buffered
    /// frontier deltas in FIFO order, and emits any deferred `TurnComplete`.
    pub fn finish_vamp(&mut self) -> Vec<ResponderEvent> {
        if self.lifecycle != BufferLifecycle::Active {
            return Vec::new();
        }
        let Some(active) = self.active_vamp.take() else {
            return Vec::new();
        };

        let mut out = Vec::new();
        if active.emitted_any {
            out.push(ResponderEvent::SegmentDone);
        }

        while let Some(buffered) = self.buffered_frontier_deltas.pop_front() {
            self.frontier_progress = FrontierProgress::SinceBoundary;
            out.push(ResponderEvent::TextDelta(buffered));
        }

        if self.deferred_turn_complete {
            self.deferred_turn_complete = false;
            self.lifecycle = BufferLifecycle::Completed;
            out.push(ResponderEvent::TurnComplete);
        }
        out
    }

    /// Marks the frontier turn as complete, deferring `TurnComplete` until an active
    /// speaking vamp segment finishes and flushes its buffered deltas.
    pub fn finish_frontier(&mut self) -> Vec<ResponderEvent> {
        if self.lifecycle != BufferLifecycle::Active {
            return Vec::new();
        }

        match self.active_vamp {
            Some(ActiveVampSegment {
                emitted_any: true, ..
            }) => {
                self.deferred_turn_complete = true;
                Vec::new()
            }
            Some(ActiveVampSegment {
                kind,
                emitted_any: false,
            }) => {
                self.active_vamp = None;
                if kind == VampSegmentKind::InitialNeutral {
                    self.initial_vamp_suppressed = true;
                }
                self.lifecycle = BufferLifecycle::Completed;
                vec![ResponderEvent::TurnComplete]
            }
            None => {
                self.lifecycle = BufferLifecycle::Completed;
                vec![ResponderEvent::TurnComplete]
            }
        }
    }

    /// Cancels the buffer on barge-in, discarding any buffered frontier deltas and
    /// ignoring all subsequent inputs.
    pub fn cancel(&mut self) {
        self.lifecycle = BufferLifecycle::Cancelled;
        self.active_vamp = None;
        self.buffered_frontier_deltas.clear();
        self.deferred_turn_complete = false;
    }
}

/// Asynchronous generator producing short local spoken vamp text deltas.
#[async_trait]
pub trait VampGenerator: Send + Sync {
    /// Streams vamp text deltas for `kind` into `delta_tx` and returns the full generated text.
    ///
    /// Implementations must honor `config.max_vamp_tokens`, `config.vamp_timeout`, and
    /// cooperative cancellation via `cancel_rx`.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Cancelled`] when `cancel_rx` becomes `true`, or another
    /// [`PortError`] on timeout, validation, or backend failure.
    async fn generate(
        &self,
        kind: &VampPromptKind,
        config: &VampConfig,
        cancel_rx: watch::Receiver<bool>,
        delta_tx: mpsc::UnboundedSender<String>,
    ) -> Result<String, PortError>;
}

/// Connection configuration for [`OllamaVampGenerator`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OllamaVampConfig {
    /// Base HTTP URL of the local Ollama server (must start with `http://`).
    pub base_url: String,
    /// Ollama model tag used for local vamp generation.
    pub model: String,
    /// Keep-alive duration string passed to Ollama (for example `"15m"`).
    pub keep_alive: String,
    /// Optional explicit `options.num_ctx` override.
    pub num_ctx: Option<u32>,
    /// TCP connection timeout. Must be non-zero.
    pub connect_timeout: Duration,
}

impl Default for OllamaVampConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_OLLAMA_BASE_URL.to_owned(),
            model: DEFAULT_OLLAMA_MODEL.to_owned(),
            keep_alive: DEFAULT_KEEP_ALIVE.to_owned(),
            num_ctx: None,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
        }
    }
}

impl OllamaVampConfig {
    /// Validates the endpoint URL, model metadata, context size, and connection timeout.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if `base_url` is not a plain `http://` URL with a
    /// non-empty host without whitespace, if `model` or `keep_alive` is empty, if `num_ctx`
    /// is `Some(0)`, or if `connect_timeout` is zero.
    pub fn validate(&self) -> Result<(), PortError> {
        let trimmed_url = self.base_url.trim();
        let Some(after_scheme) = trimmed_url.strip_prefix("http://") else {
            return Err(PortError::Failed(
                "OllamaVampConfig base_url must start with \"http://\"".to_owned(),
            ));
        };
        let host_part = after_scheme.split('/').next().unwrap_or("");
        if host_part.is_empty() || trimmed_url.chars().any(char::is_whitespace) {
            return Err(PortError::Failed(
                "OllamaVampConfig base_url must contain a valid host without whitespace".to_owned(),
            ));
        }
        if self.model.trim().is_empty() {
            return Err(PortError::Failed(
                "OllamaVampConfig model must not be empty".to_owned(),
            ));
        }
        if self.keep_alive.trim().is_empty() {
            return Err(PortError::Failed(
                "OllamaVampConfig keep_alive must not be empty".to_owned(),
            ));
        }
        if self.num_ctx == Some(0) {
            return Err(PortError::Failed(
                "OllamaVampConfig num_ctx must be non-zero when specified".to_owned(),
            ));
        }
        if self.connect_timeout.is_zero() {
            return Err(PortError::Failed(
                "OllamaVampConfig connect_timeout must be non-zero".to_owned(),
            ));
        }
        Ok(())
    }

    fn chat_url(&self) -> String {
        let base = self.base_url.trim().trim_end_matches('/');
        format!("{base}/api/chat")
    }
}

/// Tool-less local Ollama NDJSON streaming [`VampGenerator`].
#[derive(Debug, Clone)]
pub struct OllamaVampGenerator {
    config: OllamaVampConfig,
    chat_url: String,
    http_client: Client,
    output_language: Option<Language>,
}

impl OllamaVampGenerator {
    /// Validates `config` and constructs a `.no_proxy()` `reqwest`-backed vamp generator.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if [`OllamaVampConfig::validate`] fails or the HTTP
    /// client cannot be constructed.
    pub fn new(config: OllamaVampConfig) -> Result<Self, PortError> {
        config.validate()?;
        let chat_url = config.chat_url();
        let http_client = Client::builder()
            .no_proxy()
            .connect_timeout(config.connect_timeout)
            .build()
            .map_err(|err| PortError::Failed(format!("failed to build vamp HTTP client: {err}")))?;
        Ok(Self {
            config,
            chat_url,
            http_client,
            output_language: None,
        })
    }

    /// Makes both vamp prompts ask for a reply in `language`. English changes nothing.
    #[must_use]
    pub(crate) fn with_output_language(mut self, language: Option<Language>) -> Self {
        self.output_language = language;
        self
    }

    /// Returns the generator's validated [`OllamaVampConfig`].
    #[must_use]
    pub const fn config(&self) -> &OllamaVampConfig {
        &self.config
    }

    async fn generate_inner(
        &self,
        prompt: &VampPrompt,
        config: &VampConfig,
        cancel_rx: &mut watch::Receiver<bool>,
        delta_tx: &mpsc::UnboundedSender<String>,
    ) -> Result<String, PortError> {
        let body = VampChatRequest {
            model: &self.config.model,
            messages: [
                VampWireMessage {
                    role: "system",
                    content: &prompt.system,
                },
                VampWireMessage {
                    role: "user",
                    content: &prompt.user,
                },
            ],
            stream: true,
            think: false,
            keep_alive: &self.config.keep_alive,
            options: VampChatOptions {
                num_predict: config.max_vamp_tokens,
                num_ctx: self.config.num_ctx,
            },
        };

        let mut response = self
            .http_client
            .post(&self.chat_url)
            .json(&body)
            .send()
            .await
            .map_err(|err| map_reqwest_error(&err))?;

        let status = response.status();
        if !status.is_success() {
            let detail = read_limited_error_text(&mut response, MAX_ERROR_BODY_BYTES).await;
            return Err(map_http_status(status, &detail));
        }

        stream_vamp_ndjson(response, cancel_rx, delta_tx).await
    }
}

#[async_trait]
impl VampGenerator for OllamaVampGenerator {
    async fn generate(
        &self,
        kind: &VampPromptKind,
        config: &VampConfig,
        mut cancel_rx: watch::Receiver<bool>,
        delta_tx: mpsc::UnboundedSender<String>,
    ) -> Result<String, PortError> {
        config.validate()?;
        if *cancel_rx.borrow_and_update() {
            return Err(PortError::Cancelled);
        }

        let mut prompt = kind.build_prompt();
        prompt.system = with_reply_language(prompt.system, self.output_language);
        let mut inner_cancel = cancel_rx.clone();
        let work = self.generate_inner(&prompt, config, &mut inner_cancel, &delta_tx);

        tokio::select! {
            biased;
            () = wait_for_cancel(&mut cancel_rx) => Err(PortError::Cancelled),
            timed = tokio::time::timeout(config.vamp_timeout, work) => {
                match timed {
                    Ok(result) => result,
                    Err(_) => Err(PortError::Unavailable(format!(
                        "local vamp generation timed out after {:?}",
                        config.vamp_timeout
                    ))),
                }
            }
        }
    }
}

#[derive(Serialize)]
struct VampChatRequest<'a> {
    model: &'a str,
    messages: [VampWireMessage<'a>; 2],
    stream: bool,
    think: bool,
    keep_alive: &'a str,
    options: VampChatOptions,
}

#[derive(Serialize)]
struct VampWireMessage<'a> {
    role: &'static str,
    content: &'a str,
}

#[derive(Serialize)]
struct VampChatOptions {
    num_predict: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    num_ctx: Option<u32>,
}

#[derive(Deserialize)]
struct VampChatChunk {
    #[serde(default)]
    message: Option<VampChunkMessage>,
    #[serde(default)]
    done: bool,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
struct VampChunkMessage {
    #[serde(default)]
    content: String,
}

async fn stream_vamp_ndjson(
    mut response: reqwest::Response,
    cancel_rx: &mut watch::Receiver<bool>,
    delta_tx: &mpsc::UnboundedSender<String>,
) -> Result<String, PortError> {
    let mut line_buf = Vec::with_capacity(256);
    let mut collected = String::new();

    while let Some(chunk) = response.chunk().await.map_err(|err| {
        if *cancel_rx.borrow_and_update() {
            PortError::Cancelled
        } else {
            map_reqwest_error(&err)
        }
    })? {
        for &byte in &chunk {
            if line_buf.len() >= MAX_NDJSON_LINE_BYTES {
                return Err(PortError::Failed(
                    "Ollama vamp NDJSON line exceeded 4 MiB byte limit".to_owned(),
                ));
            }
            line_buf.push(byte);
            if byte == b'\n' {
                let outcome = process_vamp_ndjson_line(&line_buf, delta_tx, &mut collected)?;
                line_buf.clear();
                if outcome == LineOutcome::Done {
                    return Ok(collected);
                }
                if *cancel_rx.borrow_and_update() {
                    return Err(PortError::Cancelled);
                }
            }
        }
    }

    let trimmed = trim_ascii_whitespace(&line_buf);
    if !trimmed.is_empty()
        && process_vamp_ndjson_line(trimmed, delta_tx, &mut collected)? == LineOutcome::Done
    {
        return Ok(collected);
    }

    if *cancel_rx.borrow_and_update() {
        return Err(PortError::Cancelled);
    }

    Err(PortError::Failed(
        "Ollama vamp NDJSON stream ended prematurely before done: true".to_owned(),
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineOutcome {
    Continue,
    Done,
}

fn process_vamp_ndjson_line(
    raw_line: &[u8],
    delta_tx: &mpsc::UnboundedSender<String>,
    collected: &mut String,
) -> Result<LineOutcome, PortError> {
    let trimmed = trim_ascii_whitespace(raw_line);
    if trimmed.is_empty() {
        return Ok(LineOutcome::Continue);
    }

    let chunk: VampChatChunk = serde_json::from_slice(trimmed)
        .map_err(|err| PortError::Failed(format!("invalid Ollama vamp NDJSON chunk: {err}")))?;

    if let Some(error_msg) = chunk.error {
        return Err(PortError::Failed(format!(
            "Ollama vamp returned error: {error_msg}"
        )));
    }

    if let Some(message) = chunk.message
        && !message.content.is_empty()
    {
        collected.push_str(&message.content);
        if delta_tx.send(message.content).is_err() {
            return Ok(LineOutcome::Done);
        }
    }

    if chunk.done {
        Ok(LineOutcome::Done)
    } else {
        Ok(LineOutcome::Continue)
    }
}

fn map_reqwest_error(err: &reqwest::Error) -> PortError {
    if err.is_timeout() {
        PortError::Unavailable(format!("Ollama vamp request timed out: {err}"))
    } else if err.is_connect() || err.is_request() {
        PortError::Unavailable(format!("Ollama vamp transport error: {err}"))
    } else {
        PortError::Failed(format!("Ollama vamp HTTP error: {err}"))
    }
}

fn map_http_status(status: StatusCode, detail: &str) -> PortError {
    let code = status.as_u16();
    let msg = format!("Ollama vamp returned HTTP {code}: {detail}");
    if code == 429 || status.is_server_error() {
        PortError::Unavailable(msg)
    } else {
        PortError::Failed(msg)
    }
}

async fn read_limited_error_text(response: &mut reqwest::Response, limit: usize) -> String {
    let mut buf = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let remaining = limit.saturating_sub(buf.len());
                if remaining == 0 {
                    break;
                }
                let take = remaining.min(chunk.len());
                if let Some(slice) = chunk.get(..take) {
                    buf.extend_from_slice(slice);
                }
                if buf.len() >= limit {
                    break;
                }
            }
            Ok(None) => break,
            Err(err) => return format!("<failed to read error body: {err}>"),
        }
    }
    String::from_utf8_lossy(&buf).trim().to_owned()
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while let Some((first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

async fn wait_for_cancel(cancel_rx: &mut watch::Receiver<bool>) {
    while !*cancel_rx.borrow_and_update() {
        if cancel_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Strategy controlling when the initial neutral local vamp starts relative to frontier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VampTriggerMode {
    /// Start the neutral local vamp immediately in parallel with frontier (`--frontier-mode auto`).
    ImmediateRace,
    /// Arm `vamp_delay` and start the neutral local vamp only if frontier stays silent (`--frontier-mode always`).
    LatencyGated,
}

/// Events produced by the frontier turn stream consumed by [`VampCoordinator`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrontierEvent {
    /// Incremental substantive text delta from the frontier model.
    TextDelta(String),
    /// Frontier model started invoking a tool call.
    ToolCall {
        /// Tool name.
        name: String,
        /// Optional human-readable summary of tool arguments or purpose.
        summary: Option<String>,
    },
    /// Frontier turn finished cleanly.
    TurnComplete,
    /// Frontier turn failed with an error.
    Error(PortError),
}

/// Telemetry record of a single spoken vamp utterance emitted during a coordinated turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct VampUtterance {
    /// Prompt kind that generated this utterance.
    pub kind: VampPromptKind,
    /// Text actually emitted to the responder stream.
    pub text: String,
}

/// Event emitted by [`VampCoordinator::run_turn_classified`], keeping local vamp
/// deltas strictly separated from canonical frontier deltas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClassifiedVampEvent {
    VampTextDelta(String),
    FrontierTextDelta(String),
    ToolCall {
        id: String,
        name: String,
        arguments_json: String,
    },
    SegmentDone,
    TurnComplete,
}

/// Failure payload returned by [`VampCoordinator::run_turn_classified`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClassifiedVampFailure {
    pub(crate) error: PortError,
    pub(crate) partial: VampTurnOutcome,
    pub(crate) vamp_segment_open: bool,
}

fn classify_vamp_events(events: Vec<ResponderEvent>) -> Vec<ClassifiedVampEvent> {
    events
        .into_iter()
        .map(|event| match event {
            ResponderEvent::TextDelta(text) => ClassifiedVampEvent::VampTextDelta(text),
            ResponderEvent::ToolCall {
                id,
                name,
                arguments_json,
            } => ClassifiedVampEvent::ToolCall {
                id,
                name,
                arguments_json,
            },
            ResponderEvent::SegmentDone => ClassifiedVampEvent::SegmentDone,
            ResponderEvent::TurnComplete => ClassifiedVampEvent::TurnComplete,
        })
        .collect()
}

fn classify_frontier_events(events: Vec<ResponderEvent>) -> Vec<ClassifiedVampEvent> {
    events
        .into_iter()
        .map(|event| match event {
            ResponderEvent::TextDelta(text) => ClassifiedVampEvent::FrontierTextDelta(text),
            ResponderEvent::ToolCall {
                id,
                name,
                arguments_json,
            } => ClassifiedVampEvent::ToolCall {
                id,
                name,
                arguments_json,
            },
            ResponderEvent::SegmentDone => ClassifiedVampEvent::SegmentDone,
            ResponderEvent::TurnComplete => ClassifiedVampEvent::TurnComplete,
        })
        .collect()
}

/// Result of a coordinated turn separating canonical frontier text from vamp telemetry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VampTurnOutcome {
    /// Substantive frontier text only (strictly excludes all local vamp utterances).
    pub canonical_text: String,
    /// Local vamp utterances spoken during the turn for telemetry-only logging.
    pub vamp_utterances: Vec<VampUtterance>,
    /// Non-fatal diagnostics recorded when local vamp generation failed open.
    pub vamp_warnings: Vec<String>,
    /// `true` when the initial neutral opener vamp was suppressed by fast frontier output.
    pub initial_vamp_suppressed: bool,
}

struct InFlightVamp {
    kind: VampPromptKind,
    emitted_text: String,
    suppressed: bool,
    cancel_tx: watch::Sender<bool>,
    delta_rx: Option<mpsc::UnboundedReceiver<String>>,
    result_rx: Option<oneshot::Receiver<Result<String, PortError>>>,
    handle: Option<JoinHandle<()>>,
}

impl InFlightVamp {
    fn spawn(generator: &Arc<dyn VampGenerator>, kind: VampPromptKind, config: VampConfig) -> Self {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (delta_tx, delta_rx) = mpsc::unbounded_channel();
        let (result_tx, result_rx) = oneshot::channel();
        let task_generator = Arc::clone(generator);
        let task_kind = kind.clone();
        let handle = tokio::spawn(async move {
            let result = task_generator
                .generate(&task_kind, &config, cancel_rx, delta_tx)
                .await;
            drop(result_tx.send(result));
        });

        Self {
            kind,
            emitted_text: String::new(),
            suppressed: false,
            cancel_tx,
            delta_rx: Some(delta_rx),
            result_rx: Some(result_rx),
            handle: Some(handle),
        }
    }

    async fn finish(mut self) -> (VampPromptKind, String, bool, Option<String>) {
        self.delta_rx = None;
        let gen_result = match self.result_rx.take() {
            Some(rx) => rx.await,
            None => {
                return (
                    self.kind.clone(),
                    std::mem::take(&mut self.emitted_text),
                    self.suppressed,
                    Some("local vamp result receiver already consumed".to_owned()),
                );
            }
        };
        if let Some(handle) = self.handle.take()
            && let Err(join_err) = handle.await
        {
            return (
                self.kind.clone(),
                std::mem::take(&mut self.emitted_text),
                self.suppressed,
                Some(format!("local vamp task failed: {join_err}")),
            );
        }

        let warning = match gen_result {
            Ok(Ok(_)) => None,
            Ok(Err(PortError::Cancelled)) if self.suppressed => None,
            Ok(Err(err)) => Some(format!("local vamp failed open: {err}")),
            Err(_) => Some("local vamp result channel dropped before completion".to_owned()),
        };

        (
            self.kind.clone(),
            std::mem::take(&mut self.emitted_text),
            self.suppressed,
            warning,
        )
    }

    async fn cancel_and_join(mut self) -> (VampPromptKind, String, bool) {
        self.suppressed = true;
        let _: bool = self.cancel_tx.send_replace(true);
        self.delta_rx = None;
        if let Some(mut handle) = self.handle.take()
            && tokio::time::timeout(VAMP_CANCEL_JOIN_TIMEOUT, &mut handle)
                .await
                .is_err()
        {
            handle.abort();
            drop(handle.await);
        }
        (
            self.kind.clone(),
            std::mem::take(&mut self.emitted_text),
            self.suppressed,
        )
    }
}

impl Drop for InFlightVamp {
    fn drop(&mut self) {
        let _: bool = self.cancel_tx.send_replace(true);
        self.delta_rx = None;
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

async fn next_vamp_delta(slot: &mut Option<InFlightVamp>) -> Option<String> {
    let vamp = slot.as_mut()?;
    let rx = vamp.delta_rx.as_mut()?;
    rx.recv().await
}

struct TurnState {
    buffer: OrderedDeltaBuffer,
    in_flight_vamp: Option<InFlightVamp>,
    pending_tool_beat: Option<VampPromptKind>,
    canonical_text: String,
    vamp_utterances: Vec<VampUtterance>,
    vamp_warnings: Vec<String>,
    initial_timer_active: bool,
    initial_vamp_suppressed_by_timer: bool,
    frontier_finished: bool,
}

impl TurnState {
    fn new(trigger_mode: VampTriggerMode) -> Self {
        Self {
            buffer: OrderedDeltaBuffer::new(),
            in_flight_vamp: None,
            pending_tool_beat: None,
            canonical_text: String::new(),
            vamp_utterances: Vec::new(),
            vamp_warnings: Vec::new(),
            initial_timer_active: trigger_mode == VampTriggerMode::LatencyGated,
            initial_vamp_suppressed_by_timer: false,
            frontier_finished: false,
        }
    }

    async fn emit_events<F: FnMut(ClassifiedVampEvent)>(
        &mut self,
        events: Vec<ClassifiedVampEvent>,
        cancel_rx: &mut watch::Receiver<bool>,
        on_event: &mut F,
    ) -> Result<(), (PortError, bool)> {
        for event in events {
            if *cancel_rx.borrow_and_update() {
                let vamp_segment_open = self.buffer.is_vamp_speaking();
                self.buffer.cancel();
                self.cancel_in_flight().await;
                return Err((PortError::Cancelled, vamp_segment_open));
            }
            on_event(event);
            if *cancel_rx.borrow_and_update() {
                let vamp_segment_open = self.buffer.is_vamp_speaking();
                self.buffer.cancel();
                self.cancel_in_flight().await;
                return Err((PortError::Cancelled, vamp_segment_open));
            }
        }
        Ok(())
    }

    async fn start_vamp<F: FnMut(ClassifiedVampEvent)>(
        &mut self,
        generator: &Arc<dyn VampGenerator>,
        config: VampConfig,
        segment_kind: VampSegmentKind,
        prompt_kind: VampPromptKind,
        cancel_rx: &mut watch::Receiver<bool>,
        on_event: &mut F,
    ) -> Result<(), (PortError, bool)> {
        let events = classify_frontier_events(self.buffer.begin_vamp(segment_kind));
        self.emit_events(events, cancel_rx, on_event).await?;
        if self.buffer.is_vamp_active() {
            self.in_flight_vamp = Some(InFlightVamp::spawn(generator, prompt_kind, config));
        }
        Ok(())
    }

    async fn start_neutral_opener<F: FnMut(ClassifiedVampEvent)>(
        &mut self,
        generator: &Arc<dyn VampGenerator>,
        config: VampConfig,
        user_utterance: &str,
        cancel_rx: &mut watch::Receiver<bool>,
        on_event: &mut F,
    ) -> Result<(), (PortError, bool)> {
        let neutral = VampPromptKind::NeutralOpener {
            user_utterance: user_utterance.to_owned(),
        };
        self.start_vamp(
            generator,
            config,
            VampSegmentKind::InitialNeutral,
            neutral,
            cancel_rx,
            on_event,
        )
        .await
    }

    fn record_vamp_utterance(&mut self, kind: VampPromptKind, emitted_text: String) {
        if !emitted_text.is_empty() {
            self.vamp_utterances.push(VampUtterance {
                kind,
                text: emitted_text,
            });
        }
    }

    async fn cancel_in_flight(&mut self) {
        if let Some(vamp) = self.in_flight_vamp.take() {
            let (kind, emitted_text, _) = vamp.cancel_and_join().await;
            self.record_vamp_utterance(kind, emitted_text);
        }
    }

    fn into_outcome(self) -> VampTurnOutcome {
        VampTurnOutcome {
            canonical_text: self.canonical_text,
            vamp_utterances: self.vamp_utterances,
            vamp_warnings: self.vamp_warnings,
            initial_vamp_suppressed: self.buffer.is_initial_vamp_suppressed()
                || self.initial_vamp_suppressed_by_timer,
        }
    }

    async fn handle_frontier_event<F: FnMut(ClassifiedVampEvent)>(
        &mut self,
        event: Option<FrontierEvent>,
        generator: &Arc<dyn VampGenerator>,
        config: VampConfig,
        cancel_rx: &mut watch::Receiver<bool>,
        on_event: &mut F,
    ) -> Result<bool, (PortError, bool)> {
        match event {
            Some(FrontierEvent::TextDelta(delta)) => {
                if delta.is_empty() {
                    return Ok(false);
                }
                if self.initial_timer_active {
                    self.initial_timer_active = false;
                    self.initial_vamp_suppressed_by_timer = true;
                }
                self.pending_tool_beat = None;
                self.canonical_text.push_str(&delta);
                let events = classify_frontier_events(self.buffer.push_frontier_delta(delta));
                self.emit_events(events, cancel_rx, on_event).await?;
                if self.in_flight_vamp.is_some() && !self.buffer.is_vamp_active() {
                    self.cancel_in_flight().await;
                }
                Ok(false)
            }
            Some(FrontierEvent::ToolCall { name, summary }) => {
                self.initial_timer_active = false;
                let beat_kind = VampPromptKind::ToolStatusBeat {
                    tool_name: name,
                    tool_summary: summary,
                };
                if self.in_flight_vamp.is_none() {
                    self.start_vamp(
                        generator,
                        config,
                        VampSegmentKind::ToolStatusBeat,
                        beat_kind,
                        cancel_rx,
                        on_event,
                    )
                    .await?;
                } else if !self.buffer.is_vamp_speaking() {
                    self.cancel_in_flight().await;
                    let finish_events = classify_frontier_events(self.buffer.finish_vamp());
                    self.emit_events(finish_events, cancel_rx, on_event).await?;
                    self.start_vamp(
                        generator,
                        config,
                        VampSegmentKind::ToolStatusBeat,
                        beat_kind,
                        cancel_rx,
                        on_event,
                    )
                    .await?;
                } else {
                    self.pending_tool_beat = Some(beat_kind);
                }
                Ok(false)
            }
            Some(FrontierEvent::TurnComplete) => {
                self.initial_timer_active = false;
                self.pending_tool_beat = None;
                self.frontier_finished = true;
                let events = classify_frontier_events(self.buffer.finish_frontier());
                self.emit_events(events, cancel_rx, on_event).await?;
                if self.in_flight_vamp.is_some() && !self.buffer.is_vamp_active() {
                    self.cancel_in_flight().await;
                }
                Ok(self.buffer.is_completed())
            }
            Some(FrontierEvent::Error(err)) => {
                let vamp_segment_open = self.buffer.is_vamp_speaking();
                self.buffer.cancel();
                self.cancel_in_flight().await;
                Err((err, vamp_segment_open))
            }
            None => {
                let vamp_segment_open = self.buffer.is_vamp_speaking();
                self.buffer.cancel();
                self.cancel_in_flight().await;
                Err((
                    PortError::Failed(
                        "frontier event stream closed before TurnComplete".to_owned(),
                    ),
                    vamp_segment_open,
                ))
            }
        }
    }

    async fn handle_vamp_event<F: FnMut(ClassifiedVampEvent)>(
        &mut self,
        maybe_delta: Option<String>,
        generator: &Arc<dyn VampGenerator>,
        config: VampConfig,
        cancel_rx: &mut watch::Receiver<bool>,
        on_event: &mut F,
    ) -> Result<bool, (PortError, bool)> {
        if let Some(delta) = maybe_delta {
            if !delta.is_empty() {
                let events = classify_vamp_events(self.buffer.push_vamp_delta(delta.clone()));
                if !events.is_empty()
                    && let Some(vamp) = self.in_flight_vamp.as_mut()
                {
                    vamp.emitted_text.push_str(&delta);
                }
                self.emit_events(events, cancel_rx, on_event).await?;
            }
            Ok(false)
        } else {
            if let Some(vamp) = self.in_flight_vamp.take() {
                let (kind, emitted_text, _, warning) = vamp.finish().await;
                if let Some(msg) = warning {
                    self.vamp_warnings.push(msg);
                }
                self.record_vamp_utterance(kind, emitted_text);
            }
            if *cancel_rx.borrow_and_update() {
                let vamp_segment_open = self.buffer.is_vamp_speaking();
                self.buffer.cancel();
                return Err((PortError::Cancelled, vamp_segment_open));
            }
            let events = classify_frontier_events(self.buffer.finish_vamp());
            self.emit_events(events, cancel_rx, on_event).await?;
            if self.buffer.is_completed() {
                return Ok(true);
            }
            if !self.frontier_finished
                && let Some(next_beat) = self.pending_tool_beat.take()
            {
                self.start_vamp(
                    generator,
                    config,
                    VampSegmentKind::ToolStatusBeat,
                    next_beat,
                    cancel_rx,
                    on_event,
                )
                .await?;
            }
            Ok(false)
        }
    }
}

/// Coordinates parallel local vamps, latency timers, and tool status beats alongside a frontier stream.
pub struct VampCoordinator {
    generator: Arc<dyn VampGenerator>,
    config: VampConfig,
}

impl fmt::Debug for VampCoordinator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VampCoordinator")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl VampCoordinator {
    /// Validates `config` and constructs a new [`VampCoordinator`].
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if [`VampConfig::validate`] fails.
    pub fn new(generator: Arc<dyn VampGenerator>, config: VampConfig) -> Result<Self, PortError> {
        config.validate()?;
        Ok(Self { generator, config })
    }

    /// Returns the coordinator's validated [`VampConfig`].
    #[must_use]
    pub const fn config(&self) -> &VampConfig {
        &self.config
    }

    /// Runs a single coordinated turn, forwarding ordered [`ResponderEvent`]s to `on_event`.
    ///
    /// Returns canonical frontier text separated from local vamp telemetry utterances.
    /// Local vamp errors and timeouts fail open with a warning recorded in
    /// [`VampTurnOutcome::vamp_warnings`].
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Cancelled`] when `cancel_rx` signals barge-in cancellation,
    /// propagates frontier [`FrontierEvent::Error`] values, or returns [`PortError::Failed`]
    /// if `frontier_rx` closes before [`FrontierEvent::TurnComplete`].
    pub async fn run_turn<F>(
        &self,
        user_utterance: &str,
        trigger_mode: VampTriggerMode,
        frontier_rx: mpsc::UnboundedReceiver<FrontierEvent>,
        cancel_rx: watch::Receiver<bool>,
        mut on_event: F,
    ) -> Result<VampTurnOutcome, PortError>
    where
        F: FnMut(ResponderEvent),
    {
        self.run_turn_classified(
            user_utterance,
            trigger_mode,
            frontier_rx,
            cancel_rx,
            |event| match event {
                ClassifiedVampEvent::VampTextDelta(text)
                | ClassifiedVampEvent::FrontierTextDelta(text) => {
                    on_event(ResponderEvent::TextDelta(text));
                }
                ClassifiedVampEvent::ToolCall {
                    id,
                    name,
                    arguments_json,
                } => on_event(ResponderEvent::ToolCall {
                    id,
                    name,
                    arguments_json,
                }),
                ClassifiedVampEvent::SegmentDone => on_event(ResponderEvent::SegmentDone),
                ClassifiedVampEvent::TurnComplete => on_event(ResponderEvent::TurnComplete),
            },
        )
        .await
        .map_err(|failure| failure.error)
    }

    /// Runs a single coordinated turn while distinguishing local vamp text deltas from
    /// canonical frontier text deltas and returning partial vamp telemetry plus whether
    /// a vamp segment remained open on error or cancellation.
    pub(crate) async fn run_turn_classified<F>(
        &self,
        user_utterance: &str,
        trigger_mode: VampTriggerMode,
        mut frontier_rx: mpsc::UnboundedReceiver<FrontierEvent>,
        mut cancel_rx: watch::Receiver<bool>,
        mut on_event: F,
    ) -> Result<VampTurnOutcome, ClassifiedVampFailure>
    where
        F: FnMut(ClassifiedVampEvent),
    {
        if *cancel_rx.borrow_and_update() {
            return Err(ClassifiedVampFailure {
                error: PortError::Cancelled,
                partial: VampTurnOutcome {
                    canonical_text: String::new(),
                    vamp_utterances: Vec::new(),
                    vamp_warnings: Vec::new(),
                    initial_vamp_suppressed: false,
                },
                vamp_segment_open: false,
            });
        }

        let mut state = TurnState::new(trigger_mode);
        if trigger_mode == VampTriggerMode::ImmediateRace
            && let Err((error, vamp_segment_open)) = state
                .start_neutral_opener(
                    &self.generator,
                    self.config,
                    user_utterance,
                    &mut cancel_rx,
                    &mut on_event,
                )
                .await
        {
            return Err(ClassifiedVampFailure {
                error,
                partial: state.into_outcome(),
                vamp_segment_open,
            });
        }

        let mut initial_timer = std::pin::pin!(tokio::time::sleep(self.config.vamp_delay));

        loop {
            tokio::select! {
                biased;
                () = wait_for_cancel(&mut cancel_rx) => {
                    let vamp_segment_open = state.buffer.is_vamp_speaking();
                    state.buffer.cancel();
                    state.cancel_in_flight().await;
                    return Err(ClassifiedVampFailure {
                        error: PortError::Cancelled,
                        partial: state.into_outcome(),
                        vamp_segment_open,
                    });
                }
                frontier_event = frontier_rx.recv(), if !state.frontier_finished => {
                    match state.handle_frontier_event(frontier_event, &self.generator, self.config, &mut cancel_rx, &mut on_event).await {
                        Ok(true) => return Ok(state.into_outcome()),
                        Ok(false) => {}
                        Err((error, vamp_segment_open)) => {
                            return Err(ClassifiedVampFailure {
                                error,
                                partial: state.into_outcome(),
                                vamp_segment_open,
                            });
                        }
                    }
                }
                vamp_delta = next_vamp_delta(&mut state.in_flight_vamp), if state.in_flight_vamp.is_some() => {
                    match state.handle_vamp_event(vamp_delta, &self.generator, self.config, &mut cancel_rx, &mut on_event).await {
                        Ok(true) => return Ok(state.into_outcome()),
                        Ok(false) => {}
                        Err((error, vamp_segment_open)) => {
                            return Err(ClassifiedVampFailure {
                                error,
                                partial: state.into_outcome(),
                                vamp_segment_open,
                            });
                        }
                    }
                }
                () = &mut initial_timer, if state.initial_timer_active => {
                    state.initial_timer_active = false;
                    if let Err((error, vamp_segment_open)) = state
                        .start_neutral_opener(
                            &self.generator,
                            self.config,
                            user_utterance,
                            &mut cancel_rx,
                            &mut on_event,
                        )
                        .await
                    {
                        return Err(ClassifiedVampFailure {
                            error,
                            partial: state.into_outcome(),
                            vamp_segment_open,
                        });
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;
    use std::time::Instant;

    use serde_json::Value;

    use super::*;

    fn read_http_request(stream: &mut TcpStream) -> (String, Value) {
        let mut raw = Vec::new();
        let mut buf = [0_u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut buf).expect("read request bytes");
            assert!(n > 0, "client closed before sending full headers");
            raw.extend_from_slice(&buf[..n]);
            if let Some(pos) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                break pos.saturating_add(4);
            }
        };

        let headers_str = String::from_utf8(raw[..header_end].to_vec()).expect("UTF-8 headers");
        let content_length = headers_str
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.eq_ignore_ascii_case("content-length") {
                    value.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);

        let total_expected = header_end.saturating_add(content_length);
        while raw.len() < total_expected {
            let n = stream.read(&mut buf).expect("read request body");
            assert!(n > 0, "client closed before sending full body");
            raw.extend_from_slice(&buf[..n]);
        }

        let request_line = headers_str
            .lines()
            .next()
            .expect("HTTP request line")
            .to_owned();
        let body_json: Value =
            serde_json::from_slice(&raw[header_end..total_expected]).expect("request JSON body");
        (request_line, body_json)
    }

    fn spawn_loopback_server<F>(handler: F) -> (String, thread::JoinHandle<()>)
    where
        F: FnOnce(TcpStream) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener local_addr");
        let handle = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept loopback connection");
            handler(stream);
        });
        (format!("http://{addr}"), handle)
    }

    struct ScriptedVampGenerator {
        responses: std::sync::Mutex<VecDeque<ScriptedVampPlan>>,
        calls: AtomicUsize,
        saw_cancel: Arc<AtomicBool>,
    }

    struct ScriptedVampPlan {
        deltas: Vec<String>,
        delay_before_first: Duration,
        delay_between: Duration,
        hang_until_cancel: bool,
        final_result: Result<String, PortError>,
        started_tx: Option<oneshot::Sender<()>>,
        release_finish_rx: Option<oneshot::Receiver<()>>,
    }

    impl ScriptedVampPlan {
        fn immediate(deltas: Vec<&str>) -> Self {
            let full = deltas.join("");
            Self {
                deltas: deltas.into_iter().map(str::to_owned).collect(),
                delay_before_first: Duration::ZERO,
                delay_between: Duration::ZERO,
                hang_until_cancel: false,
                final_result: Ok(full),
                started_tx: None,
                release_finish_rx: None,
            }
        }
    }

    #[async_trait]
    impl VampGenerator for ScriptedVampGenerator {
        async fn generate(
            &self,
            _kind: &VampPromptKind,
            config: &VampConfig,
            mut cancel_rx: watch::Receiver<bool>,
            delta_tx: mpsc::UnboundedSender<String>,
        ) -> Result<String, PortError> {
            let _: usize = self.calls.fetch_add(1, Ordering::SeqCst);
            let plan = self
                .responses
                .lock()
                .expect("lock scripted responses")
                .pop_front()
                .expect("scripted response available");

            if let Some(tx) = plan.started_tx
                && tx.send(()).is_err()
            {
                // Caller may have already aborted before observing start.
            }

            if *cancel_rx.borrow_and_update() {
                self.saw_cancel.store(true, Ordering::SeqCst);
                return Err(PortError::Cancelled);
            }

            let work = async {
                if !plan.delay_before_first.is_zero() {
                    tokio::time::sleep(plan.delay_before_first).await;
                }
                for delta in plan.deltas {
                    if !plan.delay_between.is_zero() {
                        tokio::time::sleep(plan.delay_between).await;
                    }
                    if delta_tx.send(delta).is_err() {
                        return plan.final_result;
                    }
                }
                if let Some(release_rx) = plan.release_finish_rx {
                    drop(release_rx.await);
                }
                if plan.hang_until_cancel {
                    std::future::pending::<()>().await;
                }
                plan.final_result
            };

            tokio::select! {
                biased;
                () = wait_for_cancel(&mut cancel_rx) => {
                    self.saw_cancel.store(true, Ordering::SeqCst);
                    Err(PortError::Cancelled)
                }
                timed = tokio::time::timeout(config.vamp_timeout, work) => {
                    match timed {
                        Ok(res) => res,
                        Err(_) => Err(PortError::Unavailable("scripted vamp timed out".to_owned())),
                    }
                }
            }
        }
    }

    #[test]
    fn vamp_config_defaults_and_validation() {
        let cfg = VampConfig::default();
        assert_eq!(
            cfg.vamp_delay,
            Duration::from_millis(900),
            "default vamp_delay is 900ms"
        );
        assert_eq!(cfg.max_vamp_tokens, 35, "default max_vamp_tokens is 35");
        assert_eq!(
            cfg.vamp_timeout,
            Duration::from_secs(3),
            "default vamp_timeout is 3s"
        );
        assert!(cfg.validate().is_ok(), "default VampConfig validates");

        let zero_delay = VampConfig {
            vamp_delay: Duration::ZERO,
            ..cfg
        };
        assert!(
            matches!(zero_delay.validate(), Err(PortError::Failed(_))),
            "zero vamp_delay fails validation"
        );

        let zero_tokens = VampConfig {
            max_vamp_tokens: 0,
            ..cfg
        };
        assert!(
            matches!(zero_tokens.validate(), Err(PortError::Failed(_))),
            "zero max_vamp_tokens fails validation"
        );

        let zero_timeout = VampConfig {
            vamp_timeout: Duration::ZERO,
            ..cfg
        };
        assert!(
            matches!(zero_timeout.validate(), Err(PortError::Failed(_))),
            "zero vamp_timeout fails validation"
        );
    }

    #[test]
    fn ollama_vamp_config_defaults_and_validation() {
        let cfg = OllamaVampConfig::default();
        assert_eq!(cfg.base_url, DEFAULT_OLLAMA_BASE_URL, "default base_url");
        assert_eq!(cfg.model, DEFAULT_OLLAMA_MODEL, "default model");
        assert_eq!(cfg.keep_alive, DEFAULT_KEEP_ALIVE, "default keep_alive");
        assert!(cfg.validate().is_ok(), "default OllamaVampConfig validates");

        let invalid = [
            OllamaVampConfig {
                base_url: "https://127.0.0.1:11434".to_owned(),
                ..cfg.clone()
            },
            OllamaVampConfig {
                base_url: "http://".to_owned(),
                ..cfg.clone()
            },
            OllamaVampConfig {
                base_url: "http://127.0.0.1:11434/bad path".to_owned(),
                ..cfg.clone()
            },
            OllamaVampConfig {
                model: "  ".to_owned(),
                ..cfg.clone()
            },
            OllamaVampConfig {
                keep_alive: String::new(),
                ..cfg.clone()
            },
            OllamaVampConfig {
                num_ctx: Some(0),
                ..cfg.clone()
            },
            OllamaVampConfig {
                connect_timeout: Duration::ZERO,
                ..cfg
            },
        ];

        for bad in invalid {
            assert!(
                matches!(bad.validate(), Err(PortError::Failed(_))),
                "expected invalid OllamaVampConfig to fail: {bad:?}"
            );
        }
    }

    #[test]
    fn prompt_builders_and_frontier_instruction_enforce_constraints() {
        let neutral_kind = VampPromptKind::NeutralOpener {
            user_utterance: "Check quarterly revenue anomalies".to_owned(),
        };
        let neutral_a = neutral_kind.build_prompt();
        let neutral_b = build_vamp_prompt(&neutral_kind);
        assert_eq!(
            neutral_a, neutral_b,
            "neutral prompt builder is deterministic"
        );
        assert!(
            neutral_a.system.to_lowercase().contains("never guess")
                && neutral_a.system.contains("filenames")
                && neutral_a.system.contains("script names")
                && neutral_a.system.contains("answers"),
            "neutral system prompt forbids guessing filenames, script names, or answers"
        );
        assert!(
            neutral_a.user.contains("Check quarterly revenue anomalies"),
            "neutral user prompt carries utterance"
        );

        let blank_neutral = build_neutral_opener_prompt("   \n\t  ");
        assert!(
            blank_neutral.user.contains("neutral acknowledgment"),
            "blank utterance yields clean fallback neutral prompt"
        );

        let tool_with_summary = VampPromptKind::ToolStatusBeat {
            tool_name: "run_script".to_owned(),
            tool_summary: Some("revenue_query.py --quarter Q4".to_owned()),
        }
        .build_prompt();
        assert!(
            tool_with_summary
                .system
                .to_lowercase()
                .contains("never guess")
                && tool_with_summary.system.contains("filenames")
                && tool_with_summary.system.contains("script names")
                && tool_with_summary.system.contains("answers"),
            "tool beat system prompt forbids guessing"
        );
        assert!(
            tool_with_summary.user.contains("run_script")
                && tool_with_summary
                    .user
                    .contains("revenue_query.py --quarter Q4"),
            "tool beat prompt carries tool name and summary"
        );

        let tool_blank = build_tool_status_beat_prompt("   ", Some("   "));
        assert!(
            tool_blank.user.contains("the requested tool"),
            "blank tool name uses deterministic fallback"
        );

        assert!(
            FRONTIER_AFTER_VAMP_INSTRUCTION.contains("already delivered")
                && FRONTIER_AFTER_VAMP_INSTRUCTION.contains("Skip greetings")
                && FRONTIER_AFTER_VAMP_INSTRUCTION.contains("preambles"),
            "frontier instruction forbids repeat opener"
        );
    }

    #[test]
    fn ordered_delta_buffer_vamp_then_frontier_and_deferred_complete() {
        let mut buf = OrderedDeltaBuffer::new();
        assert!(
            buf.begin_vamp(VampSegmentKind::InitialNeutral).is_empty(),
            "begin_vamp before any speech emits no events"
        );
        assert!(buf.is_vamp_active(), "vamp is active");
        assert!(!buf.is_vamp_speaking(), "vamp not yet speaking");

        assert_eq!(
            buf.push_vamp_delta("Looking into that.".to_owned()),
            vec![ResponderEvent::TextDelta("Looking into that.".to_owned())],
            "vamp delta emits immediately"
        );
        assert!(buf.is_vamp_speaking(), "vamp is now speaking");

        assert!(
            buf.push_frontier_delta("First clause. ".to_owned())
                .is_empty(),
            "frontier delta buffered during active vamp"
        );
        assert!(
            buf.push_frontier_delta("Second clause.".to_owned())
                .is_empty(),
            "second frontier delta buffered in FIFO order"
        );
        assert_eq!(buf.buffered_delta_count(), 2, "two deltas buffered");

        assert!(
            buf.finish_frontier().is_empty(),
            "TurnComplete deferred while vamp is still speaking"
        );
        assert!(
            buf.has_deferred_turn_complete(),
            "deferred flag set while vamp speaks"
        );

        assert_eq!(
            buf.finish_vamp(),
            vec![
                ResponderEvent::SegmentDone,
                ResponderEvent::TextDelta("First clause. ".to_owned()),
                ResponderEvent::TextDelta("Second clause.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "finish_vamp emits SegmentDone, flushes FIFO deltas, then emits deferred TurnComplete"
        );
        assert_eq!(buf.buffered_delta_count(), 0, "buffer emptied after flush");
        assert!(buf.is_completed(), "buffer marked completed");
    }

    #[test]
    fn ordered_delta_buffer_fast_frontier_suppresses_initial_vamp() {
        let mut buf = OrderedDeltaBuffer::new();
        assert!(
            buf.begin_vamp(VampSegmentKind::InitialNeutral).is_empty(),
            "initial neutral vamp armed"
        );
        assert_eq!(
            buf.push_frontier_delta("Instant answer.".to_owned()),
            vec![ResponderEvent::TextDelta("Instant answer.".to_owned())],
            "fast frontier delta emits immediately and suppresses unstarted vamp"
        );
        assert!(
            buf.is_initial_vamp_suppressed(),
            "initial vamp suppression recorded"
        );
        assert!(!buf.is_vamp_active(), "suppressed vamp is no longer active");
        assert!(
            buf.push_vamp_delta("Late opener.".to_owned()).is_empty(),
            "late vamp delta ignored after suppression"
        );
        assert_eq!(
            buf.finish_frontier(),
            vec![ResponderEvent::TurnComplete],
            "frontier completes immediately without SegmentDone"
        );

        let mut buf_late = OrderedDeltaBuffer::new();
        assert_eq!(
            buf_late.push_frontier_delta("Already talking.".to_owned()),
            vec![ResponderEvent::TextDelta("Already talking.".to_owned())],
            "frontier emits before begin_vamp"
        );
        assert!(
            buf_late
                .begin_vamp(VampSegmentKind::InitialNeutral)
                .is_empty(),
            "begin_vamp(InitialNeutral) suppressed after frontier started"
        );
        assert!(
            buf_late.is_initial_vamp_suppressed(),
            "late begin_vamp sets suppressed flag"
        );
        assert!(
            !buf_late.is_vamp_active(),
            "suppressed begin_vamp stays inactive"
        );
    }

    #[test]
    fn ordered_delta_buffer_multi_tool_beats_and_cancel_discard() {
        let mut buf = OrderedDeltaBuffer::new();
        assert!(
            buf.begin_vamp(VampSegmentKind::ToolStatusBeat).is_empty(),
            "first tool beat starts cleanly"
        );
        assert_eq!(
            buf.push_vamp_delta("Checking logs.".to_owned()),
            vec![ResponderEvent::TextDelta("Checking logs.".to_owned())],
            "first tool beat emits"
        );
        assert_eq!(
            buf.finish_vamp(),
            vec![ResponderEvent::SegmentDone],
            "first tool beat closes with SegmentDone"
        );
        assert!(
            buf.begin_vamp(VampSegmentKind::ToolStatusBeat).is_empty(),
            "second tool beat starts after SegmentDone without duplicate SegmentDone"
        );
        assert_eq!(
            buf.push_vamp_delta("Running query.".to_owned()),
            vec![ResponderEvent::TextDelta("Running query.".to_owned())],
            "second tool beat emits"
        );
        assert_eq!(
            buf.begin_vamp(VampSegmentKind::ToolStatusBeat),
            vec![ResponderEvent::SegmentDone],
            "starting third beat while second spoke emits SegmentDone boundary"
        );
        assert_eq!(
            buf.push_vamp_delta("Formatting summary.".to_owned()),
            vec![ResponderEvent::TextDelta("Formatting summary.".to_owned())],
            "third tool beat emits"
        );
        assert!(
            buf.push_frontier_delta("Should be discarded.".to_owned())
                .is_empty(),
            "frontier delta buffered during third beat"
        );

        buf.cancel();
        assert!(buf.is_cancelled(), "buffer marked cancelled");
        assert_eq!(
            buf.buffered_delta_count(),
            0,
            "cancel discards buffered frontier deltas"
        );
        assert!(
            buf.finish_vamp().is_empty(),
            "finish_vamp ignored after cancel"
        );
        assert!(
            buf.push_frontier_delta("Ignored.".to_owned()).is_empty(),
            "frontier delta ignored after cancel"
        );
        assert!(
            buf.push_vamp_delta("Ignored.".to_owned()).is_empty(),
            "vamp delta ignored after cancel"
        );
        assert!(
            buf.finish_frontier().is_empty(),
            "finish_frontier ignored after cancel"
        );
        assert!(
            buf.begin_vamp(VampSegmentKind::ToolStatusBeat).is_empty(),
            "begin_vamp ignored after cancel"
        );
    }

    #[tokio::test]
    async fn ollama_vamp_generator_streams_ndjson_and_sends_tool_less_payload() {
        let (base_url, handle) = spawn_loopback_server(|mut stream| {
            let (request_line, body) = read_http_request(&mut stream);
            assert!(
                request_line.starts_with("POST /api/chat "),
                "expected POST /api/chat, got {request_line}"
            );
            assert!(
                body.get("tools").is_none(),
                "vamp request must be tool-less: {body}"
            );
            assert_eq!(body["stream"], Value::Bool(true), "stream must be true");
            assert_eq!(body["think"], Value::Bool(false), "think must be false");
            assert_eq!(body["keep_alive"], "10m", "keep_alive matches config");
            assert_eq!(
                body["options"]["num_predict"], 24,
                "num_predict matches max_vamp_tokens"
            );
            assert_eq!(
                body["options"]["num_ctx"], 4096,
                "num_ctx forwarded when configured"
            );
            assert_eq!(body["messages"][0]["role"], "system", "first role system");
            assert_eq!(body["messages"][1]["role"], "user", "second role user");

            let ndjson = concat!(
                "{\"message\":{\"content\":\"One moment, \"},\"done\":false}\n",
                "{\"message\":{\"content\":\"checking now.\"},\"done\":false}\n",
                "{\"message\":{\"content\":\"\"},\"done\":true}\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ndjson}",
                ndjson.len()
            );
            stream.write_all(resp.as_bytes()).expect("write response");
        });

        let generator = OllamaVampGenerator::new(OllamaVampConfig {
            base_url,
            model: "qwen4:test".to_owned(),
            keep_alive: "10m".to_owned(),
            num_ctx: Some(4096),
            connect_timeout: Duration::from_secs(2),
        })
        .expect("construct OllamaVampGenerator");

        let vamp_cfg = VampConfig {
            vamp_delay: Duration::from_millis(200),
            max_vamp_tokens: 24,
            vamp_timeout: Duration::from_secs(2),
        };
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (delta_tx, mut delta_rx) = mpsc::unbounded_channel();

        let full = generator
            .generate(
                &VampPromptKind::NeutralOpener {
                    user_utterance: "Summarize our metrics".to_owned(),
                },
                &vamp_cfg,
                cancel_rx,
                delta_tx,
            )
            .await
            .expect("vamp generation succeeds");

        let mut received = Vec::new();
        while let Some(chunk) = delta_rx.recv().await {
            received.push(chunk);
        }

        assert_eq!(
            received,
            vec!["One moment, ".to_owned(), "checking now.".to_owned()],
            "deltas streamed in order"
        );
        assert_eq!(full, "One moment, checking now.", "full text accumulated");
        handle.join().expect("server thread finishes");
    }

    #[tokio::test]
    async fn vamp_system_prompts_follow_the_output_language() {
        let kinds = [
            VampPromptKind::NeutralOpener {
                user_utterance: "Where is the station?".to_owned(),
            },
            VampPromptKind::ToolStatusBeat {
                tool_name: "read_file".to_owned(),
                tool_summary: None,
            },
        ];
        for kind in kinds {
            for language in [None, Some(Language::English), Some(Language::Japanese)] {
                let (body_tx, body_rx) = std::sync::mpsc::channel();
                let (base_url, handle) = spawn_loopback_server(move |mut stream| {
                    let (_line, body) = read_http_request(&mut stream);
                    body_tx.send(body).expect("record body");
                    let ndjson = "{\"message\":{\"content\":\"Ok.\"},\"done\":true}\n";
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ndjson}",
                        ndjson.len()
                    )
                    .expect("write response");
                });
                let generator = OllamaVampGenerator::new(OllamaVampConfig {
                    base_url,
                    ..OllamaVampConfig::default()
                })
                .expect("construct generator")
                .with_output_language(language);
                let (_cancel_tx, cancel_rx) = watch::channel(false);
                let (delta_tx, _delta_rx) = mpsc::unbounded_channel();
                let spoken = generator
                    .generate(&kind, &VampConfig::default(), cancel_rx, delta_tx)
                    .await
                    .expect("vamp generation succeeds");
                assert_eq!(spoken, "Ok.");
                handle.join().expect("server thread finishes");

                let body = body_rx.recv().expect("request body");
                let base = kind.build_prompt().system;
                let expected = language.map_or_else(
                    || base.clone(),
                    |language| {
                        format!(
                            "{base}\n\nWrite every reply in {language}, whatever language the user \
                             speaks."
                        )
                    },
                );
                assert_eq!(body["messages"][0]["content"], Value::from(expected));
            }
        }
    }

    #[tokio::test]
    async fn ollama_vamp_generator_enforces_timeout() {
        let (base_url, handle) = spawn_loopback_server(|mut stream| {
            drop(read_http_request(&mut stream));
            thread::sleep(Duration::from_millis(300));
            drop(stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"));
        });

        let generator = OllamaVampGenerator::new(OllamaVampConfig {
            base_url,
            ..OllamaVampConfig::default()
        })
        .expect("construct generator");

        let vamp_cfg = VampConfig {
            vamp_delay: Duration::from_millis(50),
            max_vamp_tokens: 16,
            vamp_timeout: Duration::from_millis(60),
        };
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (delta_tx, _delta_rx) = mpsc::unbounded_channel();

        let started = Instant::now();
        let err = generator
            .generate(
                &VampPromptKind::NeutralOpener {
                    user_utterance: "Slow server test".to_owned(),
                },
                &vamp_cfg,
                cancel_rx,
                delta_tx,
            )
            .await
            .expect_err("timeout expected");
        assert!(
            matches!(err, PortError::Unavailable(_)),
            "timeout returns Unavailable, got {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "timeout fired promptly"
        );
        handle.join().expect("server thread finishes");
    }

    #[tokio::test]
    async fn ollama_vamp_generator_cancels_cooperatively_mid_stream() {
        let (sent_first_tx, sent_first_rx) = oneshot::channel();
        let (base_url, handle) = spawn_loopback_server(move |mut stream| {
            drop(read_http_request(&mut stream));
            let first = "{\"message\":{\"content\":\"Working on it\"},\"done\":false}\n";
            let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n";
            stream.write_all(headers.as_bytes()).expect("write headers");
            stream
                .write_all(first.as_bytes())
                .expect("write first line");
            stream.flush().expect("flush first line");
            sent_first_tx
                .send(())
                .expect("receiver waiting for first line");
            thread::sleep(Duration::from_millis(300));
        });

        let generator = OllamaVampGenerator::new(OllamaVampConfig {
            base_url,
            ..OllamaVampConfig::default()
        })
        .expect("construct generator");

        let vamp_cfg = VampConfig {
            vamp_delay: Duration::from_millis(50),
            max_vamp_tokens: 20,
            vamp_timeout: Duration::from_secs(2),
        };
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (delta_tx, mut delta_rx) = mpsc::unbounded_channel();

        let gen_handle = tokio::spawn(async move {
            generator
                .generate(
                    &VampPromptKind::NeutralOpener {
                        user_utterance: "Cancel me".to_owned(),
                    },
                    &vamp_cfg,
                    cancel_rx,
                    delta_tx,
                )
                .await
        });

        sent_first_rx.await.expect("first line sent");
        let first_delta = delta_rx.recv().await.expect("received first delta");
        assert_eq!(first_delta, "Working on it", "first delta arrived");

        let started = Instant::now();
        let _: bool = cancel_tx.send_replace(true);
        let result = gen_handle.await.expect("generator task completes");
        assert_eq!(
            result,
            Err(PortError::Cancelled),
            "cooperative cancel returns PortError::Cancelled"
        );
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "cancellation stopped stream promptly"
        );
        handle.join().expect("server thread finishes");
    }

    #[tokio::test]
    async fn ollama_vamp_generator_maps_http_and_ndjson_errors() {
        let (err_url, err_handle) = spawn_loopback_server(|mut stream| {
            drop(read_http_request(&mut stream));
            let body = "{\"error\":\"model missing\"}";
            let resp = format!(
                "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).expect("write 404");
        });

        let generator = OllamaVampGenerator::new(OllamaVampConfig {
            base_url: err_url,
            ..OllamaVampConfig::default()
        })
        .expect("construct generator");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (delta_tx, _delta_rx) = mpsc::unbounded_channel();
        let status_err = generator
            .generate(
                &VampPromptKind::NeutralOpener {
                    user_utterance: "Hi".to_owned(),
                },
                &VampConfig::default(),
                cancel_rx,
                delta_tx,
            )
            .await
            .expect_err("404 must fail");
        assert!(
            matches!(status_err, PortError::Failed(ref msg) if msg.contains("404")),
            "expected HTTP 404 failure, got {status_err:?}"
        );
        err_handle.join().expect("404 server thread finishes");

        let (eof_url, eof_handle) = spawn_loopback_server(|mut stream| {
            drop(read_http_request(&mut stream));
            let body = "{\"message\":{\"content\":\"Half\"},\"done\":false}\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream
                .write_all(resp.as_bytes())
                .expect("write truncated body");
        });
        let eof_gen = OllamaVampGenerator::new(OllamaVampConfig {
            base_url: eof_url,
            ..OllamaVampConfig::default()
        })
        .expect("construct eof generator");
        let (_c2, cr2) = watch::channel(false);
        let (dtx2, _drx2) = mpsc::unbounded_channel();
        let eof_err = eof_gen
            .generate(
                &VampPromptKind::NeutralOpener {
                    user_utterance: "Hi".to_owned(),
                },
                &VampConfig::default(),
                cr2,
                dtx2,
            )
            .await
            .expect_err("premature EOF must fail");
        assert!(
            matches!(eof_err, PortError::Failed(ref msg) if msg.contains("prematurely")),
            "expected premature EOF failure, got {eof_err:?}"
        );
        eof_handle.join().expect("EOF server thread finishes");
    }

    #[tokio::test]
    async fn coordinator_immediate_race_buffers_and_separates_canonical_text() {
        let (started_tx, started_rx) = oneshot::channel();
        let saw_cancel = Arc::new(AtomicBool::new(false));
        let fake = Arc::new(ScriptedVampGenerator {
            responses: std::sync::Mutex::new(VecDeque::from([ScriptedVampPlan {
                deltas: vec!["One moment. ".to_owned(), "Let me check.".to_owned()],
                delay_before_first: Duration::ZERO,
                delay_between: Duration::from_millis(30),
                hang_until_cancel: false,
                final_result: Ok("One moment. Let me check.".to_owned()),
                started_tx: Some(started_tx),
                release_finish_rx: None,
            }])),
            calls: AtomicUsize::new(0),
            saw_cancel,
        });

        let coordinator =
            VampCoordinator::new(fake, VampConfig::default()).expect("construct coordinator");
        let (frontier_tx, frontier_rx) = mpsc::unbounded_channel();
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let mut events = Vec::new();

        let feeder = tokio::spawn(async move {
            started_rx.await.expect("vamp started");
            tokio::time::sleep(Duration::from_millis(45)).await;
            frontier_tx
                .send(FrontierEvent::TextDelta("Revenue rose ".to_owned()))
                .expect("send frontier delta 1");
            frontier_tx
                .send(FrontierEvent::TextDelta("five percent.".to_owned()))
                .expect("send frontier delta 2");
            frontier_tx
                .send(FrontierEvent::TurnComplete)
                .expect("send TurnComplete");
        });

        let outcome = coordinator
            .run_turn(
                "How did revenue trend?",
                VampTriggerMode::ImmediateRace,
                frontier_rx,
                cancel_rx,
                |ev| events.push(ev),
            )
            .await
            .expect("coordinated turn succeeds");
        feeder.await.expect("feeder finishes");

        assert_eq!(
            events,
            vec![
                ResponderEvent::TextDelta("One moment. ".to_owned()),
                ResponderEvent::TextDelta("Let me check.".to_owned()),
                ResponderEvent::SegmentDone,
                ResponderEvent::TextDelta("Revenue rose ".to_owned()),
                ResponderEvent::TextDelta("five percent.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "events emitted in strict vamp -> SegmentDone -> frontier FIFO -> TurnComplete order"
        );
        assert_eq!(
            outcome.canonical_text, "Revenue rose five percent.",
            "canonical text excludes all vamp utterances"
        );
        assert_eq!(
            outcome.vamp_utterances.len(),
            1,
            "one vamp utterance captured for telemetry"
        );
        assert_eq!(
            outcome.vamp_utterances[0].text, "One moment. Let me check.",
            "vamp utterance text preserved separately"
        );
        assert!(
            outcome.vamp_warnings.is_empty(),
            "no warnings on clean vamp turn"
        );
        assert!(
            !outcome.initial_vamp_suppressed,
            "initial vamp was spoken, not suppressed"
        );
    }

    #[tokio::test]
    async fn coordinator_latency_gated_triggers_on_slow_frontier_and_suppresses_on_fast() {
        let saw_cancel = Arc::new(AtomicBool::new(false));
        let slow_fake = Arc::new(ScriptedVampGenerator {
            responses: std::sync::Mutex::new(VecDeque::from([ScriptedVampPlan::immediate(vec![
                "Still checking.",
            ])])),
            calls: AtomicUsize::new(0),
            saw_cancel: Arc::clone(&saw_cancel),
        });
        let cfg = VampConfig {
            vamp_delay: Duration::from_millis(40),
            max_vamp_tokens: 20,
            vamp_timeout: Duration::from_secs(1),
        };
        let slow_gen: Arc<dyn VampGenerator> = Arc::<ScriptedVampGenerator>::clone(&slow_fake);
        let slow_coord = VampCoordinator::new(slow_gen, cfg).expect("slow coordinator");
        let (ftx, frx) = mpsc::unbounded_channel();
        let (_ctx, crx) = watch::channel(false);
        let mut slow_events = Vec::new();
        let slow_feeder = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(90)).await;
            ftx.send(FrontierEvent::TextDelta("Done.".to_owned()))
                .expect("send slow frontier delta");
            ftx.send(FrontierEvent::TurnComplete)
                .expect("send slow TurnComplete");
        });
        let slow_outcome = slow_coord
            .run_turn(
                "Slow question",
                VampTriggerMode::LatencyGated,
                frx,
                crx,
                |ev| slow_events.push(ev),
            )
            .await
            .expect("slow latency-gated turn succeeds");
        slow_feeder.await.expect("slow feeder finishes");
        assert_eq!(
            slow_fake.calls.load(Ordering::SeqCst),
            1,
            "slow frontier triggers neutral vamp after vamp_delay"
        );
        assert_eq!(
            slow_events,
            vec![
                ResponderEvent::TextDelta("Still checking.".to_owned()),
                ResponderEvent::SegmentDone,
                ResponderEvent::TextDelta("Done.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "latency-gated vamp emits before slow frontier text"
        );
        assert_eq!(
            slow_outcome.canonical_text, "Done.",
            "canonical text excludes latency-gated vamp"
        );

        let fast_fake = Arc::new(ScriptedVampGenerator {
            responses: std::sync::Mutex::new(VecDeque::new()),
            calls: AtomicUsize::new(0),
            saw_cancel,
        });
        let fast_gen: Arc<dyn VampGenerator> = Arc::<ScriptedVampGenerator>::clone(&fast_fake);
        let fast_coord = VampCoordinator::new(fast_gen, cfg).expect("fast coordinator");
        let (fast_tx, fast_rx) = mpsc::unbounded_channel();
        let (_fast_cancel_tx, fast_cancel_rx) = watch::channel(false);
        let mut fast_events = Vec::new();
        fast_tx
            .send(FrontierEvent::TextDelta("Fast answer.".to_owned()))
            .expect("send fast delta");
        fast_tx
            .send(FrontierEvent::TurnComplete)
            .expect("send fast TurnComplete");
        let fast_outcome = fast_coord
            .run_turn(
                "Fast question",
                VampTriggerMode::LatencyGated,
                fast_rx,
                fast_cancel_rx,
                |ev| fast_events.push(ev),
            )
            .await
            .expect("fast latency-gated turn succeeds");
        assert_eq!(
            fast_fake.calls.load(Ordering::SeqCst),
            0,
            "fast frontier suppresses vamp generator completely"
        );
        assert!(
            fast_outcome.initial_vamp_suppressed,
            "suppression flag reported for fast frontier"
        );
        assert_eq!(
            fast_events,
            vec![
                ResponderEvent::TextDelta("Fast answer.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "fast frontier emits directly with no SegmentDone"
        );
    }

    #[tokio::test]
    async fn coordinator_emits_multi_tool_status_beats_and_fails_open_on_error_and_timeout() {
        let saw_cancel = Arc::new(AtomicBool::new(false));
        let fake = Arc::new(ScriptedVampGenerator {
            responses: std::sync::Mutex::new(VecDeque::from([
                ScriptedVampPlan::immediate(vec!["Reading the config."]),
                ScriptedVampPlan::immediate(vec!["Running the query."]),
                ScriptedVampPlan {
                    deltas: Vec::new(),
                    delay_before_first: Duration::ZERO,
                    delay_between: Duration::ZERO,
                    hang_until_cancel: false,
                    final_result: Err(PortError::Unavailable("ollama down".to_owned())),
                    started_tx: None,
                    release_finish_rx: None,
                },
                ScriptedVampPlan {
                    deltas: Vec::new(),
                    delay_before_first: Duration::from_millis(200),
                    delay_between: Duration::ZERO,
                    hang_until_cancel: false,
                    final_result: Ok(String::new()),
                    started_tx: None,
                    release_finish_rx: None,
                },
            ])),
            calls: AtomicUsize::new(0),
            saw_cancel,
        });

        let cfg = VampConfig {
            vamp_delay: Duration::from_millis(500),
            max_vamp_tokens: 20,
            vamp_timeout: Duration::from_millis(50),
        };
        let coord = VampCoordinator::new(fake, cfg).expect("construct coordinator");
        let (ftx, frx) = mpsc::unbounded_channel();
        let (_ctx, crx) = watch::channel(false);
        let mut events = Vec::new();

        let feeder = tokio::spawn(async move {
            let calls = [
                ("read_file", Some("config.toml")),
                ("run_script", Some("metrics.py")),
                ("search_files", None),
                ("list_files", None),
            ];
            for (name, summary) in calls {
                ftx.send(FrontierEvent::ToolCall {
                    name: name.to_owned(),
                    summary: summary.map(str::to_owned),
                })
                .expect("send tool call");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::time::sleep(Duration::from_millis(70)).await;
            ftx.send(FrontierEvent::TextDelta("All checks finished.".to_owned()))
                .expect("send final text");
            ftx.send(FrontierEvent::TurnComplete)
                .expect("send TurnComplete");
        });

        let outcome = coord
            .run_turn(
                "Run diagnostics",
                VampTriggerMode::LatencyGated,
                frx,
                crx,
                |ev| events.push(ev),
            )
            .await
            .expect("turn fails open across vamp error and timeout");
        feeder.await.expect("feeder finishes");

        assert_eq!(
            events,
            vec![
                ResponderEvent::TextDelta("Reading the config.".to_owned()),
                ResponderEvent::SegmentDone,
                ResponderEvent::TextDelta("Running the query.".to_owned()),
                ResponderEvent::SegmentDone,
                ResponderEvent::TextDelta("All checks finished.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "multi-tool beats separated cleanly by SegmentDone and errors fail open"
        );
        assert_eq!(
            outcome.canonical_text, "All checks finished.",
            "canonical text excludes all status beats"
        );
        assert_eq!(
            outcome.vamp_utterances.len(),
            2,
            "only spoken status beats recorded in telemetry"
        );
        assert_eq!(
            outcome.vamp_warnings.len(),
            2,
            "error and timeout both recorded as fail-open warnings"
        );
    }

    #[tokio::test]
    async fn coordinator_barge_in_cancels_vamp_and_discards_buffered_deltas() {
        let (started_tx, started_rx) = oneshot::channel();
        let saw_cancel = Arc::new(AtomicBool::new(false));
        let fake = Arc::new(ScriptedVampGenerator {
            responses: std::sync::Mutex::new(VecDeque::from([ScriptedVampPlan {
                deltas: vec!["Checking now.".to_owned()],
                delay_before_first: Duration::ZERO,
                delay_between: Duration::ZERO,
                hang_until_cancel: true,
                final_result: Ok("Checking now.".to_owned()),
                started_tx: Some(started_tx),
                release_finish_rx: None,
            }])),
            calls: AtomicUsize::new(0),
            saw_cancel: Arc::clone(&saw_cancel),
        });

        let coord = VampCoordinator::new(fake, VampConfig::default()).expect("construct coord");
        let (ftx, frx) = mpsc::unbounded_channel();
        let (ctx, crx) = watch::channel(false);
        let mut events = Vec::new();

        let feeder = tokio::spawn(async move {
            started_rx.await.expect("vamp started");
            tokio::time::sleep(Duration::from_millis(20)).await;
            ftx.send(FrontierEvent::TextDelta(
                "Buffered secret answer.".to_owned(),
            ))
            .expect("send buffered delta");
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _: bool = ctx.send_replace(true);
        });

        let result = coord
            .run_turn(
                "Long request",
                VampTriggerMode::ImmediateRace,
                frx,
                crx,
                |ev| events.push(ev),
            )
            .await;
        feeder.await.expect("feeder finishes");

        assert_eq!(
            result,
            Err(PortError::Cancelled),
            "barge-in returns PortError::Cancelled"
        );
        assert!(
            saw_cancel.load(Ordering::SeqCst),
            "in-flight vamp observed cooperative cancellation"
        );
        assert!(
            !events.contains(&ResponderEvent::TextDelta(
                "Buffered secret answer.".to_owned()
            )),
            "buffered frontier delta discarded on barge-in"
        );
    }

    #[tokio::test]
    async fn coordinator_propagates_frontier_error_and_cancels_vamp() {
        let (started_tx, started_rx) = oneshot::channel();
        let saw_cancel = Arc::new(AtomicBool::new(false));
        let fake = Arc::new(ScriptedVampGenerator {
            responses: std::sync::Mutex::new(VecDeque::from([ScriptedVampPlan {
                deltas: vec!["One second.".to_owned()],
                delay_before_first: Duration::ZERO,
                delay_between: Duration::ZERO,
                hang_until_cancel: true,
                final_result: Ok("One second.".to_owned()),
                started_tx: Some(started_tx),
                release_finish_rx: None,
            }])),
            calls: AtomicUsize::new(0),
            saw_cancel: Arc::clone(&saw_cancel),
        });

        let coord = VampCoordinator::new(fake, VampConfig::default()).expect("construct coord");
        let (ftx, frx) = mpsc::unbounded_channel();
        let (_ctx, crx) = watch::channel(false);
        let mut events = Vec::new();

        let feeder = tokio::spawn(async move {
            started_rx.await.expect("vamp started");
            tokio::time::sleep(Duration::from_millis(20)).await;
            ftx.send(FrontierEvent::Error(PortError::Unavailable(
                "frontier outage".to_owned(),
            )))
            .expect("send frontier error");
        });

        let err = coord
            .run_turn(
                "Fail frontier",
                VampTriggerMode::ImmediateRace,
                frx,
                crx,
                |ev| events.push(ev),
            )
            .await
            .expect_err("frontier error must propagate");
        feeder.await.expect("feeder finishes");

        assert_eq!(
            err,
            PortError::Unavailable("frontier outage".to_owned()),
            "frontier error propagated verbatim"
        );
        assert!(
            saw_cancel.load(Ordering::SeqCst),
            "in-flight vamp cancelled on frontier error"
        );
    }

    #[test]
    fn ordered_delta_buffer_direct_beat_rollover_flushes_buffered_deltas_and_honors_deferred_complete()
     {
        let mut buf = OrderedDeltaBuffer::new();
        assert!(
            buf.begin_vamp(VampSegmentKind::ToolStatusBeat).is_empty(),
            "first beat starts cleanly"
        );
        assert_eq!(
            buf.push_vamp_delta("Beat one.".to_owned()),
            vec![ResponderEvent::TextDelta("Beat one.".to_owned())],
            "first beat speaks"
        );
        assert!(
            buf.push_frontier_delta("A".to_owned()).is_empty(),
            "frontier A buffered behind beat one"
        );
        assert_eq!(
            buf.begin_vamp(VampSegmentKind::ToolStatusBeat),
            vec![
                ResponderEvent::SegmentDone,
                ResponderEvent::TextDelta("A".to_owned()),
                ResponderEvent::SegmentDone,
            ],
            "direct rollover flushes A after SegmentDone before arming beat two"
        );
        assert_eq!(
            buf.buffered_delta_count(),
            0,
            "buffered frontier delta A is flushed on rollover"
        );
        assert_eq!(
            buf.push_frontier_delta("B".to_owned()),
            vec![ResponderEvent::TextDelta("B".to_owned())],
            "frontier B suppresses unstarted beat two and emits immediately"
        );
        assert_eq!(
            buf.finish_frontier(),
            vec![ResponderEvent::TurnComplete],
            "frontier completes cleanly with zero stranded deltas"
        );

        let mut deferred_buf = OrderedDeltaBuffer::new();
        assert!(
            deferred_buf
                .begin_vamp(VampSegmentKind::ToolStatusBeat)
                .is_empty(),
            "deferred test beat starts cleanly"
        );
        assert_eq!(
            deferred_buf.push_vamp_delta("Beat one.".to_owned()),
            vec![ResponderEvent::TextDelta("Beat one.".to_owned())],
            "deferred test beat speaks"
        );
        assert!(
            deferred_buf.push_frontier_delta("A".to_owned()).is_empty(),
            "frontier A buffered behind speaking beat"
        );
        assert!(
            deferred_buf.finish_frontier().is_empty(),
            "TurnComplete deferred while beat speaks"
        );
        assert_eq!(
            deferred_buf.begin_vamp(VampSegmentKind::ToolStatusBeat),
            vec![
                ResponderEvent::SegmentDone,
                ResponderEvent::TextDelta("A".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "direct rollover flushes A and honors deferred TurnComplete"
        );
        assert!(
            deferred_buf.is_completed(),
            "deferred TurnComplete marks buffer completed"
        );
        assert!(
            !deferred_buf.is_vamp_active(),
            "no new beat armed after deferred TurnComplete"
        );
        assert_eq!(
            deferred_buf.buffered_delta_count(),
            0,
            "no buffered deltas remain after deferred rollover"
        );
    }

    #[tokio::test]
    async fn coordinator_stops_flush_and_cancels_when_cancelled_during_segment_done_callback() {
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let saw_cancel = Arc::new(AtomicBool::new(false));
        let fake = Arc::new(ScriptedVampGenerator {
            responses: std::sync::Mutex::new(VecDeque::from([ScriptedVampPlan {
                deltas: vec!["One moment.".to_owned()],
                delay_before_first: Duration::ZERO,
                delay_between: Duration::ZERO,
                hang_until_cancel: false,
                final_result: Ok("One moment.".to_owned()),
                started_tx: Some(started_tx),
                release_finish_rx: Some(release_rx),
            }])),
            calls: AtomicUsize::new(0),
            saw_cancel,
        });

        let coord = VampCoordinator::new(fake, VampConfig::default()).expect("construct coord");
        let (frontier_tx, frontier_rx) = mpsc::unbounded_channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let cancel_on_segment_done = cancel_tx.clone();
        let mut events = Vec::new();
        let mut seen_vamp_delta = false;

        let (vamp_emitted_tx, vamp_emitted_rx) = oneshot::channel();
        let mut vamp_emitted_opt = Some(vamp_emitted_tx);

        let feeder = tokio::spawn(async move {
            started_rx.await.expect("vamp started");
            vamp_emitted_rx.await.expect("vamp delta emitted");
            frontier_tx
                .send(FrontierEvent::TextDelta("Buffered answer.".to_owned()))
                .expect("send buffered frontier delta");
            frontier_tx
                .send(FrontierEvent::TurnComplete)
                .expect("send deferred TurnComplete");
            tokio::time::sleep(Duration::from_millis(15)).await;
            release_tx.send(()).expect("release vamp completion");
        });

        let result = coord
            .run_turn(
                "Cancel during flush",
                VampTriggerMode::ImmediateRace,
                frontier_rx,
                cancel_rx,
                |ev| {
                    if matches!(ev, ResponderEvent::TextDelta(_)) && !seen_vamp_delta {
                        seen_vamp_delta = true;
                        if let Some(tx) = vamp_emitted_opt.take()
                            && tx.send(()).is_err()
                        {
                            // Feeder already exited.
                        }
                    }
                    let is_segment_done = matches!(ev, ResponderEvent::SegmentDone);
                    events.push(ev);
                    if is_segment_done {
                        let _: bool = cancel_on_segment_done.send_replace(true);
                    }
                },
            )
            .await;
        feeder.await.expect("feeder finishes");

        assert_eq!(
            result,
            Err(PortError::Cancelled),
            "cancellation signalled during SegmentDone stops flush and returns Cancelled"
        );
        assert_eq!(
            events,
            vec![
                ResponderEvent::TextDelta("One moment.".to_owned()),
                ResponderEvent::SegmentDone,
            ],
            "buffered frontier delta and deferred TurnComplete must not be delivered after cancel"
        );
    }

    #[test]
    fn vamp_prompt_kind_and_utterance_serde_snake_case_round_trip() {
        let opener = VampUtterance {
            kind: VampPromptKind::NeutralOpener {
                user_utterance: "Check the logs".to_owned(),
            },
            text: "Let me look into that.".to_owned(),
        };
        let opener_json = serde_json::to_value(&opener).expect("serialize opener");
        assert!(
            opener_json
                .get("kind")
                .and_then(|k| k.get("neutral_opener"))
                .is_some(),
            "VampPromptKind::NeutralOpener must serialize as snake_case"
        );
        let opener_back: VampUtterance =
            serde_json::from_value(opener_json).expect("deserialize opener");
        assert_eq!(opener_back, opener, "opener round-trips losslessly");

        let beat = VampUtterance {
            kind: VampPromptKind::ToolStatusBeat {
                tool_name: "run_script".to_owned(),
                tool_summary: Some("analyze.py".to_owned()),
            },
            text: "Running the analysis script now.".to_owned(),
        };
        let beat_json = serde_json::to_value(&beat).expect("serialize beat");
        assert!(
            beat_json
                .get("kind")
                .and_then(|k| k.get("tool_status_beat"))
                .is_some(),
            "VampPromptKind::ToolStatusBeat must serialize as snake_case"
        );
        let beat_back: VampUtterance = serde_json::from_value(beat_json).expect("deserialize beat");
        assert_eq!(beat_back, beat, "tool status beat round-trips losslessly");
    }

    #[tokio::test]
    async fn run_turn_classified_separates_vamp_and_frontier_deltas() {
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let (vamp_emitted_tx, vamp_emitted_rx) = oneshot::channel();
        let fake = Arc::new(ScriptedVampGenerator {
            responses: std::sync::Mutex::new(VecDeque::from([ScriptedVampPlan {
                deltas: vec!["One moment.".to_owned()],
                delay_before_first: Duration::ZERO,
                delay_between: Duration::ZERO,
                hang_until_cancel: false,
                final_result: Ok("One moment.".to_owned()),
                started_tx: Some(started_tx),
                release_finish_rx: Some(release_rx),
            }])),
            calls: AtomicUsize::new(0),
            saw_cancel: Arc::new(AtomicBool::new(false)),
        });

        let coord = VampCoordinator::new(fake, VampConfig::default()).expect("construct coord");
        let (frontier_tx, frontier_rx) = mpsc::unbounded_channel();
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let mut events = Vec::new();
        let mut vamp_emitted_opt = Some(vamp_emitted_tx);

        let feeder = tokio::spawn(async move {
            started_rx.await.expect("vamp started");
            vamp_emitted_rx.await.expect("vamp delta emitted");
            frontier_tx
                .send(FrontierEvent::TextDelta("Frontier answer.".to_owned()))
                .expect("send frontier delta");
            frontier_tx
                .send(FrontierEvent::TurnComplete)
                .expect("send TurnComplete");
            release_tx.send(()).expect("release vamp completion");
        });

        let outcome = coord
            .run_turn_classified(
                "What happened?",
                VampTriggerMode::ImmediateRace,
                frontier_rx,
                cancel_rx,
                |ev| {
                    if matches!(ev, ClassifiedVampEvent::VampTextDelta(_))
                        && let Some(tx) = vamp_emitted_opt.take()
                    {
                        let _sent: Result<(), ()> = tx.send(());
                    }
                    events.push(ev);
                },
            )
            .await
            .expect("classified turn succeeds");
        feeder.await.expect("feeder finishes");

        assert_eq!(
            events,
            vec![
                ClassifiedVampEvent::VampTextDelta("One moment.".to_owned()),
                ClassifiedVampEvent::SegmentDone,
                ClassifiedVampEvent::FrontierTextDelta("Frontier answer.".to_owned()),
                ClassifiedVampEvent::TurnComplete,
            ],
            "classified events distinguish local vamp vs canonical frontier deltas"
        );
        assert_eq!(outcome.canonical_text, "Frontier answer.");
        assert_eq!(outcome.vamp_utterances.len(), 1);
    }

    #[tokio::test]
    async fn run_turn_classified_snapshots_vamp_segment_open_on_frontier_error() {
        let (started_tx, started_rx) = oneshot::channel();
        let (vamp_emitted_tx, vamp_emitted_rx) = oneshot::channel();
        let fake = Arc::new(ScriptedVampGenerator {
            responses: std::sync::Mutex::new(VecDeque::from([ScriptedVampPlan {
                deltas: vec!["Checking now.".to_owned()],
                delay_before_first: Duration::ZERO,
                delay_between: Duration::ZERO,
                hang_until_cancel: true,
                final_result: Err(PortError::Cancelled),
                started_tx: Some(started_tx),
                release_finish_rx: None,
            }])),
            calls: AtomicUsize::new(0),
            saw_cancel: Arc::new(AtomicBool::new(false)),
        });
        let coord = VampCoordinator::new(fake, VampConfig::default()).expect("construct coord");
        let (frontier_tx, frontier_rx) = mpsc::unbounded_channel();
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let mut vamp_emitted_opt = Some(vamp_emitted_tx);

        let feeder = tokio::spawn(async move {
            started_rx.await.expect("vamp started");
            vamp_emitted_rx.await.expect("vamp delta emitted");
            frontier_tx
                .send(FrontierEvent::Error(PortError::Unavailable(
                    "rate limited".to_owned(),
                )))
                .expect("send error");
        });

        let failure = coord
            .run_turn_classified(
                "Run query",
                VampTriggerMode::ImmediateRace,
                frontier_rx,
                cancel_rx,
                |ev| {
                    if matches!(ev, ClassifiedVampEvent::VampTextDelta(_))
                        && let Some(tx) = vamp_emitted_opt.take()
                    {
                        let _sent: Result<(), ()> = tx.send(());
                    }
                },
            )
            .await
            .expect_err("frontier error must return ClassifiedVampFailure");
        feeder.await.expect("feeder finishes");

        assert!(
            failure.vamp_segment_open,
            "vamp_segment_open must be snapshotted true before cancel"
        );
        assert_eq!(
            failure.error,
            PortError::Unavailable("rate limited".to_owned())
        );
        assert_eq!(failure.partial.vamp_utterances.len(), 1);
        assert_eq!(
            failure
                .partial
                .vamp_utterances
                .first()
                .map(|u| u.text.as_str()),
            Some("Checking now.")
        );
    }

    #[tokio::test]
    async fn run_turn_classified_snapshots_vamp_segment_closed_after_segment_done_cancel() {
        let (started2_tx, started2_rx) = oneshot::channel();
        let fake2 = Arc::new(ScriptedVampGenerator {
            responses: std::sync::Mutex::new(VecDeque::from([ScriptedVampPlan {
                deltas: vec!["Done opener.".to_owned()],
                delay_before_first: Duration::ZERO,
                delay_between: Duration::ZERO,
                hang_until_cancel: false,
                final_result: Err(PortError::Failed("minor vamp issue".to_owned())),
                started_tx: Some(started2_tx),
                release_finish_rx: None,
            }])),
            calls: AtomicUsize::new(0),
            saw_cancel: Arc::new(AtomicBool::new(false)),
        });
        let coord2 = VampCoordinator::new(fake2, VampConfig::default()).expect("construct coord2");
        let (_frontier2_tx, frontier2_rx) = mpsc::unbounded_channel();
        let (cancel2_tx, cancel2_rx) = watch::channel(false);
        let cancel2_on_done = cancel2_tx.clone();
        let (done_seen_tx, done_seen_rx) = oneshot::channel();
        let mut done_seen_opt = Some(done_seen_tx);

        let waiter = tokio::spawn(async move {
            started2_rx.await.expect("vamp2 started");
            done_seen_rx.await.expect("SegmentDone observed");
        });

        let cancel_failure = coord2
            .run_turn_classified(
                "Run query 2",
                VampTriggerMode::ImmediateRace,
                frontier2_rx,
                cancel2_rx,
                |ev| {
                    if matches!(ev, ClassifiedVampEvent::SegmentDone) {
                        if let Some(tx) = done_seen_opt.take() {
                            let _sent: Result<(), ()> = tx.send(());
                        }
                        let _: bool = cancel2_on_done.send_replace(true);
                    }
                },
            )
            .await
            .expect_err("cancel after SegmentDone must return ClassifiedVampFailure");
        waiter.await.expect("waiter finishes");

        assert!(
            !cancel_failure.vamp_segment_open,
            "vamp_segment_open must be false after SegmentDone was emitted"
        );
        assert_eq!(cancel_failure.error, PortError::Cancelled);
        assert_eq!(cancel_failure.partial.vamp_utterances.len(), 1);
        assert_eq!(
            cancel_failure.partial.vamp_warnings.len(),
            1,
            "partial vamp warning must be retained on cancellation"
        );
    }
}
