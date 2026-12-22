//! Zero-tokio `ureq` NDJSON streaming client for Ollama's `POST /api/chat` endpoint.

use std::io::{self, BufRead, BufReader, Read};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use ureq::Agent;
use voice_core::ports::{CancelCheck, LlmClient, PortError};
use voice_core::{ChatMessage, ChatRole, Language, ResponderEvent, TurnId};

use super::reply_language::with_reply_language;

/// Default local Ollama HTTP base URL.
pub const DEFAULT_OLLAMA_BASE_URL: &str = "http://127.0.0.1:11434";

/// Default local Ollama model tag pinned in the Phase 1 voice architecture.
pub const DEFAULT_OLLAMA_MODEL: &str = "qwen4:35b-a3b-dflash2-nvfp4";

/// Default Ollama model residency keep-alive duration.
pub const DEFAULT_KEEP_ALIVE: &str = "15m";

/// Default spoken-response system prompt instructing short natural answers without markdown.
pub const DEFAULT_SYSTEM_PROMPT: &str = "You are a helpful local voice assistant. Reply in concise, natural spoken sentences suitable for text-to-speech. Never use markdown formatting, bullet lists, numbered lists, headings, tables, emojis, or code blocks.";

/// Maximum number of normalized domain terms appended to Ollama's system prompt.
pub const MAX_LLM_VOCAB_TERMS: usize = 64;

/// Maximum character length of the `"Known domain terms: ..."` line appended to Ollama's system prompt.
pub const MAX_LLM_VOCAB_HINT_CHARS: usize = 512;

/// Ollama Cloud model names the Setup picker offers under their own label, in display order.
pub const OLLAMA_CLOUD_MODELS: [&str; 4] = [
    "glm-5.3-flash:cloud",
    "glm-5.4:cloud",
    "deepseek-v4.1-flash:1214-cloud",
    "deepseek-v4-pro:cloud",
];

const MAX_LIST_BODY_BYTES: u64 = 4 * 1024 * 1024;

const LLM_VOCAB_HINT_PREFIX: &str = "Known domain terms: ";
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(30);
const CANCEL_POLL_SLICE: Duration = Duration::from_millis(10);
const MAX_NDJSON_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;
const MAX_WARMUP_BODY_BYTES: usize = 1024 * 1024;

/// Configuration for [`OllamaLlmClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OllamaConfig {
    /// Base HTTP URL of the local Ollama server (must start with `http://`).
    pub base_url: String,
    /// Ollama model tag to invoke.
    pub model: String,
    /// Keep-alive duration string passed to Ollama (for example `"15m"`).
    pub keep_alive: String,
    /// System prompt prepended to every chat request when non-empty.
    pub system_prompt: String,
    /// Custom vocabulary terms hinted to Ollama via [`Self::effective_system_prompt`].
    pub vocabulary: Vec<String>,
    /// TCP connection timeout. Must be non-zero.
    pub connect_timeout: Duration,
    /// Idle read / response-header timeout. Must be non-zero.
    pub read_timeout: Duration,
}

impl Default for OllamaConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_OLLAMA_BASE_URL.to_owned(),
            model: DEFAULT_OLLAMA_MODEL.to_owned(),
            keep_alive: DEFAULT_KEEP_ALIVE.to_owned(),
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_owned(),
            vocabulary: Vec::new(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            read_timeout: DEFAULT_READ_TIMEOUT,
        }
    }
}

impl OllamaConfig {
    /// Validates that endpoint URL, model metadata, and timeouts are well-formed.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if `base_url` is not a plain `http://` URL with a
    /// non-empty host, if `model` or `keep_alive` is empty, or if any timeout is zero.
    pub fn validate(&self) -> Result<(), PortError> {
        let trimmed_url = self.base_url.trim();
        let Some(after_scheme) = trimmed_url.strip_prefix("http://") else {
            return Err(PortError::Failed(
                "OllamaConfig base_url must start with \"http://\"".to_owned(),
            ));
        };
        let host_part = after_scheme.split('/').next().unwrap_or("");
        if host_part.is_empty() || trimmed_url.chars().any(char::is_whitespace) {
            return Err(PortError::Failed(
                "OllamaConfig base_url must contain a valid host without whitespace".to_owned(),
            ));
        }
        if self.model.trim().is_empty() {
            return Err(PortError::Failed(
                "OllamaConfig model must not be empty".to_owned(),
            ));
        }
        if self.keep_alive.trim().is_empty() {
            return Err(PortError::Failed(
                "OllamaConfig keep_alive must not be empty".to_owned(),
            ));
        }
        if self.connect_timeout.is_zero() {
            return Err(PortError::Failed(
                "OllamaConfig connect_timeout must be non-zero".to_owned(),
            ));
        }
        if self.read_timeout.is_zero() {
            return Err(PortError::Failed(
                "OllamaConfig read_timeout must be non-zero".to_owned(),
            ));
        }
        Ok(())
    }

    fn chat_url(&self) -> String {
        let base = self.base_url.trim().trim_end_matches('/');
        format!("{base}/api/chat")
    }

    /// Returns [`Self::system_prompt`] with a bounded `"Known domain terms: ..."` line
    /// appended when [`Self::vocabulary`] contains at least one normalized term that fits
    /// within [`MAX_LLM_VOCAB_HINT_CHARS`], or [`Self::system_prompt`] byte-identically otherwise.
    #[must_use]
    pub fn effective_system_prompt(&self) -> String {
        format_effective_system_prompt(&self.system_prompt, &self.vocabulary)
    }
}

pub(crate) fn format_effective_system_prompt(system_prompt: &str, vocabulary: &[String]) -> String {
    let normalized = crate::vocab::normalize_vocabulary_terms(vocabulary);
    if normalized.is_empty() {
        return system_prompt.to_owned();
    }

    let mut hint = String::from(LLM_VOCAB_HINT_PREFIX);
    let mut hint_chars = hint.chars().count();
    let mut included = 0_usize;
    for term in normalized.into_iter().take(MAX_LLM_VOCAB_TERMS) {
        let sep = if included == 0 { "" } else { ", " };
        let addition_chars = sep.chars().count().saturating_add(term.chars().count());
        if hint_chars.saturating_add(addition_chars) > MAX_LLM_VOCAB_HINT_CHARS {
            break;
        }
        hint.push_str(sep);
        hint.push_str(&term);
        hint_chars = hint_chars.saturating_add(addition_chars);
        included = included.saturating_add(1);
    }

    if included == 0 {
        return system_prompt.to_owned();
    }
    if system_prompt.trim().is_empty() {
        return hint;
    }
    if system_prompt.ends_with('\n') {
        format!("{system_prompt}{hint}")
    } else {
        format!("{system_prompt}\n{hint}")
    }
}

/// Blocking zero-tokio Ollama streaming client implementing [`LlmClient`].
#[derive(Debug, Clone)]
pub struct OllamaLlmClient {
    config: OllamaConfig,
    chat_url: String,
    effective_system_prompt: String,
    temperature: Option<f32>,
}

impl OllamaLlmClient {
    /// Validates `config` and constructs a configured [`OllamaLlmClient`].
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if [`OllamaConfig::validate`] fails.
    pub fn new(config: OllamaConfig) -> Result<Self, PortError> {
        config.validate()?;
        let chat_url = config.chat_url();
        let effective_system_prompt = config.effective_system_prompt();
        Ok(Self {
            config,
            chat_url,
            effective_system_prompt,
            temperature: None,
        })
    }

    /// Makes the system prompt ask for every reply in `language`. `None` changes nothing.
    #[must_use]
    pub(crate) fn with_output_language(mut self, language: Option<Language>) -> Self {
        self.effective_system_prompt =
            with_reply_language(self.config.effective_system_prompt(), language);
        self
    }

    /// Pins the sampling temperature of chat requests instead of using the model's default.
    #[must_use]
    pub(crate) const fn with_temperature(mut self, temperature: f32) -> Self {
        self.temperature = Some(temperature);
        self
    }

    fn build_agent(&self) -> Agent {
        Agent::config_builder()
            .proxy(None)
            .http_status_as_error(false)
            .timeout_connect(Some(self.config.connect_timeout))
            .timeout_recv_response(Some(self.config.read_timeout))
            .timeout_per_read(Some(self.config.read_timeout))
            .build()
            .new_agent()
    }

    /// Returns the client's validated [`OllamaConfig`].
    #[must_use]
    pub const fn config(&self) -> &OllamaConfig {
        &self.config
    }

    /// Sends a warm-up `POST /api/chat` request to load the configured model into memory.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Unavailable`] on transport/connect failure or [`PortError::Failed`]
    /// if Ollama returns a non-success HTTP status, malformed JSON, or an error payload.
    pub fn warm_up(&self) -> Result<(), PortError> {
        let request = OllamaChatRequest {
            model: &self.config.model,
            messages: Vec::new(),
            stream: false,
            think: false,
            keep_alive: &self.config.keep_alive,
            options: None,
        };
        let payload = serde_json::to_vec(&request)
            .map_err(|err| PortError::Failed(format!("failed to serialize warm_up body: {err}")))?;

        let agent = self.build_agent();
        let mut response = agent
            .post(&self.chat_url)
            .header("content-type", "application/json")
            .send(payload.as_slice())
            .map_err(map_ureq_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let detail = read_error_snippet(response.body_mut().as_reader());
            return Err(PortError::Failed(format!(
                "Ollama warm_up returned HTTP {status}: {detail}"
            )));
        }

        let mut body_bytes = Vec::new();
        let mut limited = response
            .into_body()
            .into_reader()
            .take(u64::try_from(MAX_WARMUP_BODY_BYTES).unwrap_or(u64::MAX));
        let _bytes_read: usize = limited
            .read_to_end(&mut body_bytes)
            .map_err(|err| map_warmup_io_error(&err))?;

        let parsed: OllamaChatChunk = serde_json::from_slice(&body_bytes).map_err(|err| {
            PortError::Failed(format!("Ollama warm_up returned invalid JSON: {err}"))
        })?;
        if let Some(error_msg) = parsed.error {
            return Err(PortError::Failed(format!(
                "Ollama warm_up returned error: {error_msg}"
            )));
        }
        Ok(())
    }
}

impl LlmClient for OllamaLlmClient {
    fn stream_response(
        &mut self,
        turn_id: TurnId,
        messages: &[ChatMessage],
        cancel: &dyn CancelCheck,
        on_event: &mut dyn FnMut(ResponderEvent),
    ) -> Result<(), PortError> {
        if cancel.is_cancelled(turn_id) {
            return Err(PortError::Cancelled);
        }

        let wire_messages = build_wire_messages(&self.effective_system_prompt, messages);
        let request = OllamaChatRequest {
            model: &self.config.model,
            messages: wire_messages,
            stream: true,
            think: false,
            keep_alive: &self.config.keep_alive,
            options: self
                .temperature
                .map(|temperature| OllamaChatOptions { temperature }),
        };
        let payload = serde_json::to_vec(&request)
            .map_err(|err| PortError::Failed(format!("failed to serialize chat body: {err}")))?;

        let turn_agent = self.build_agent();
        let shutdown_agent = turn_agent.clone();
        let chat_url = self.chat_url.clone();
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            run_http_stream(&turn_agent, &chat_url, &payload, &tx);
        });
        let guard = StreamIoGuard {
            shutdown_agent: Some(shutdown_agent),
            handle: Some(handle),
        };

        let result = poll_stream_events(&rx, turn_id, cancel, on_event);
        drop(rx);

        match result {
            Ok(()) => {
                guard.finish();
                Ok(())
            }
            Err(err) => {
                guard.cancel_and_join();
                if cancel.is_cancelled(turn_id) {
                    Err(PortError::Cancelled)
                } else {
                    Err(err)
                }
            }
        }
    }
}

enum StreamMsg {
    HeadersReady,
    Event(ResponderEvent),
    Error(PortError),
}

struct StreamIoGuard {
    shutdown_agent: Option<Agent>,
    handle: Option<JoinHandle<()>>,
}

impl StreamIoGuard {
    fn finish(mut self) {
        self.shutdown_agent = None;
        if let Some(handle) = self.handle.take() {
            drop(handle.join());
        }
    }

    fn cancel_and_join(mut self) {
        if let Some(agent) = self.shutdown_agent.take() {
            agent.shutdown();
        }
        if let Some(handle) = self.handle.take() {
            drop(handle.join());
        }
    }
}

impl Drop for StreamIoGuard {
    fn drop(&mut self) {
        if let Some(agent) = self.shutdown_agent.take() {
            agent.shutdown();
        }
        if let Some(handle) = self.handle.take() {
            drop(handle.join());
        }
    }
}

fn poll_stream_events(
    rx: &Receiver<StreamMsg>,
    turn_id: TurnId,
    cancel: &dyn CancelCheck,
    on_event: &mut dyn FnMut(ResponderEvent),
) -> Result<(), PortError> {
    loop {
        if cancel.is_cancelled(turn_id) {
            return Err(PortError::Cancelled);
        }

        match rx.recv_timeout(CANCEL_POLL_SLICE) {
            Ok(StreamMsg::HeadersReady) => {
                if cancel.is_cancelled(turn_id) {
                    return Err(PortError::Cancelled);
                }
            }
            Ok(StreamMsg::Event(event)) => {
                if cancel.is_cancelled(turn_id) {
                    return Err(PortError::Cancelled);
                }
                let is_complete = matches!(event, ResponderEvent::TurnComplete);
                on_event(event);
                if cancel.is_cancelled(turn_id) {
                    return Err(PortError::Cancelled);
                }
                if is_complete {
                    return Ok(());
                }
            }
            Ok(StreamMsg::Error(err)) => return Err(err),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(PortError::Failed(
                    "Ollama stream worker disconnected before TurnComplete".to_owned(),
                ));
            }
        }
    }
}

fn run_http_stream(agent: &Agent, chat_url: &str, payload: &[u8], tx: &Sender<StreamMsg>) {
    let response = match agent
        .post(chat_url)
        .header("content-type", "application/json")
        .send(payload)
    {
        Ok(resp) => resp,
        Err(err) => {
            drop(tx.send(StreamMsg::Error(map_ureq_error(err))));
            return;
        }
    };

    let status = response.status().as_u16();
    if !response.status().is_success() {
        let mut response = response;
        let detail = read_error_snippet(response.body_mut().as_reader());
        drop(tx.send(StreamMsg::Error(PortError::Failed(format!(
            "Ollama chat returned HTTP {status}: {detail}"
        )))));
        return;
    }

    if tx.send(StreamMsg::HeadersReady).is_err() {
        return;
    }

    if let Err(err) = stream_ndjson_body(response.into_body().into_reader(), tx) {
        drop(tx.send(StreamMsg::Error(err)));
    }
}

#[derive(Serialize)]
struct OllamaChatRequest<'a> {
    model: &'a str,
    messages: Vec<OllamaWireMessage<'a>>,
    stream: bool,
    think: bool,
    keep_alive: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<OllamaChatOptions>,
}

#[derive(Serialize)]
struct OllamaChatOptions {
    temperature: f32,
}

#[derive(Serialize)]
struct OllamaWireMessage<'a> {
    role: &'static str,
    content: &'a str,
}

#[derive(Deserialize)]
struct OllamaChatChunk {
    #[serde(default)]
    message: Option<OllamaChunkMessage>,
    #[serde(default)]
    done: bool,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
struct OllamaChunkMessage {
    #[serde(default)]
    content: String,
}

fn build_wire_messages<'a>(
    system_prompt: &'a str,
    messages: &'a [ChatMessage],
) -> Vec<OllamaWireMessage<'a>> {
    let extra = usize::from(!system_prompt.trim().is_empty());
    let mut out = Vec::with_capacity(messages.len().saturating_add(extra));
    if !system_prompt.trim().is_empty() {
        out.push(OllamaWireMessage {
            role: "system",
            content: system_prompt,
        });
    }
    for msg in messages {
        let role = match msg.role {
            ChatRole::User => "user",
            ChatRole::Assistant => "assistant",
        };
        out.push(OllamaWireMessage {
            role,
            content: &msg.content,
        });
    }
    out
}

fn stream_ndjson_body<R: Read>(reader: R, tx: &Sender<StreamMsg>) -> Result<(), PortError> {
    let mut buf_reader = BufReader::new(reader);
    let mut line_buf = Vec::with_capacity(512);

    loop {
        match read_bounded_line(&mut buf_reader, &mut line_buf, MAX_NDJSON_LINE_BYTES) {
            Ok(ReadLineStatus::Line) => {
                let trimmed = trim_ascii_whitespace(&line_buf);
                let finished = if trimmed.is_empty() {
                    false
                } else {
                    process_ndjson_line(trimmed, tx)?
                };
                line_buf.clear();

                if finished {
                    return Ok(());
                }
            }
            Ok(ReadLineStatus::Eof) => {
                let trimmed = trim_ascii_whitespace(&line_buf);
                if !trimmed.is_empty() && process_ndjson_line(trimmed, tx)? {
                    return Ok(());
                }
                return Err(PortError::Failed(
                    "Ollama NDJSON stream ended prematurely before done: true".to_owned(),
                ));
            }
            Ok(ReadLineStatus::LineTooLong) => {
                return Err(PortError::Failed(
                    "Ollama NDJSON line exceeded maximum byte limit".to_owned(),
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => {
                return Err(map_stream_io_error(&err));
            }
        }
    }
}

enum ReadLineStatus {
    Line,
    Eof,
    LineTooLong,
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<ReadLineStatus> {
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(ReadLineStatus::Eof);
        }
        if let Some(nl_idx) = available.iter().position(|&byte| byte == b'\n') {
            let take_len = nl_idx.saturating_add(1);
            if buf.len().saturating_add(take_len) > max_bytes {
                return Ok(ReadLineStatus::LineTooLong);
            }
            if let Some(chunk) = available.get(..take_len) {
                buf.extend_from_slice(chunk);
            }
            reader.consume(take_len);
            return Ok(ReadLineStatus::Line);
        }
        let chunk_len = available.len();
        if buf.len().saturating_add(chunk_len) > max_bytes {
            return Ok(ReadLineStatus::LineTooLong);
        }
        buf.extend_from_slice(available);
        reader.consume(chunk_len);
    }
}

fn process_ndjson_line(line_bytes: &[u8], tx: &Sender<StreamMsg>) -> Result<bool, PortError> {
    let chunk: OllamaChatChunk = serde_json::from_slice(line_bytes)
        .map_err(|err| PortError::Failed(format!("invalid Ollama NDJSON chunk: {err}")))?;

    if let Some(error_msg) = chunk.error {
        return Err(PortError::Failed(format!(
            "Ollama returned error: {error_msg}"
        )));
    }

    if let Some(message) = chunk.message
        && !message.content.is_empty()
        && tx
            .send(StreamMsg::Event(ResponderEvent::TextDelta(message.content)))
            .is_err()
    {
        return Ok(true);
    }

    if chunk.done {
        drop(tx.send(StreamMsg::Event(ResponderEvent::TurnComplete)));
        return Ok(true);
    }

    Ok(false)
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

#[derive(Deserialize)]
struct TagsResponse {
    #[serde(default)]
    models: Vec<TagsModel>,
}

#[derive(Deserialize)]
struct TagsModel {
    name: String,
}

#[derive(Deserialize)]
struct ShowResponse {
    #[serde(default)]
    capabilities: Vec<String>,
}

fn read_limited_body(
    response: &mut ureq::http::Response<ureq::Body>,
) -> Result<Vec<u8>, PortError> {
    let mut bytes = Vec::new();
    let _read: usize = response
        .body_mut()
        .as_reader()
        .take(MAX_LIST_BODY_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|err| PortError::Unavailable(format!("Ollama response read failed: {err}")))?;
    Ok(bytes)
}

fn model_supports_completion(agent: &Agent, base: &str, name: &str) -> bool {
    let payload = serde_json::json!({ "model": name }).to_string();
    let Ok(mut response) = agent
        .post(&format!("{base}/api/show"))
        .header("content-type", "application/json")
        .send(payload.as_bytes())
    else {
        return false;
    };
    if !response.status().is_success() {
        return false;
    }
    let Ok(bytes) = read_limited_body(&mut response) else {
        return false;
    };
    serde_json::from_slice::<ShowResponse>(&bytes)
        .is_ok_and(|show| show.capabilities.iter().any(|cap| cap == "completion"))
}

/// Lists the local Ollama models that support chat completion, sorted by name.
///
/// Calls `GET /api/tags` on `base_url`, then keeps each model whose `POST /api/show` response
/// lists `completion` in `capabilities`. Models whose `/api/show` call fails are skipped, and
/// names in [`OLLAMA_CLOUD_MODELS`] are dropped because the picker shows them separately.
///
/// # Errors
///
/// Returns [`PortError::Unavailable`] when the server cannot be reached, or
/// [`PortError::Failed`] when `/api/tags` returns an error status or invalid JSON.
pub fn list_chat_models(base_url: &str) -> Result<Vec<String>, PortError> {
    let base = base_url.trim().trim_end_matches('/');
    let agent: Agent = Agent::config_builder()
        .proxy(None)
        .http_status_as_error(false)
        .timeout_connect(Some(DEFAULT_CONNECT_TIMEOUT))
        .timeout_global(Some(DEFAULT_READ_TIMEOUT))
        .build()
        .new_agent();
    let mut response = agent
        .get(&format!("{base}/api/tags"))
        .call()
        .map_err(map_ureq_error)?;
    let status = response.status();
    if !status.is_success() {
        return Err(PortError::Failed(format!(
            "Ollama /api/tags returned HTTP {}",
            status.as_u16()
        )));
    }
    let bytes = read_limited_body(&mut response)?;
    let tags: TagsResponse = serde_json::from_slice(&bytes).map_err(|err| {
        PortError::Failed(format!("Ollama /api/tags returned invalid JSON: {err}"))
    })?;
    let mut names: Vec<String> = tags
        .models
        .into_iter()
        .map(|model| model.name)
        .filter(|name| !OLLAMA_CLOUD_MODELS.contains(&name.as_str()))
        .filter(|name| model_supports_completion(&agent, base, name))
        .collect();
    names.sort();
    names.dedup();
    Ok(names)
}

fn map_ureq_error(err: ureq::Error) -> PortError {
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "ureq::Error is #[non_exhaustive]"
    )]
    match err {
        ureq::Error::Io(io_err) => PortError::Unavailable(format!("Ollama I/O error: {io_err}")),
        ureq::Error::Timeout(timeout) => {
            PortError::Unavailable(format!("Ollama request timed out ({timeout})"))
        }
        ureq::Error::HostNotFound => {
            PortError::Unavailable("Ollama host could not be resolved".to_owned())
        }
        ureq::Error::ConnectionFailed => {
            PortError::Unavailable("Ollama connection failed".to_owned())
        }
        ureq::Error::ConnectProxyFailed(detail) => {
            PortError::Unavailable(format!("Ollama proxy connection failed: {detail}"))
        }
        other => PortError::Failed(format!("Ollama HTTP error: {other}")),
    }
}

fn map_warmup_io_error(err: &io::Error) -> PortError {
    if let Some(ureq_err) = err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<ureq::Error>())
    {
        #[expect(
            clippy::wildcard_enum_match_arm,
            reason = "ureq::Error is #[non_exhaustive]"
        )]
        return match ureq_err {
            ureq::Error::Timeout(_) | ureq::Error::Io(_) => {
                PortError::Unavailable(format!("Ollama warm_up transport error: {err}"))
            }
            _ => PortError::Failed(format!("Ollama warm_up body failed: {err}")),
        };
    }
    PortError::Failed(format!("Ollama warm_up body read failed: {err}"))
}

fn map_stream_io_error(err: &io::Error) -> PortError {
    if let Some(ureq_err) = err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<ureq::Error>())
    {
        #[expect(
            clippy::wildcard_enum_match_arm,
            reason = "ureq::Error is #[non_exhaustive]"
        )]
        return match ureq_err {
            ureq::Error::Timeout(timeout) => {
                PortError::Unavailable(format!("Ollama stream timed out ({timeout})"))
            }
            ureq::Error::Protocol(_)
            | ureq::Error::BodyExceedsLimit(_)
            | ureq::Error::BodyStalled => PortError::Failed(format!(
                "Ollama stream ended with HTTP framing error: {err}"
            )),
            _ => PortError::Failed(format!("Ollama stream read failed: {err}")),
        };
    }
    if matches!(
        err.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    ) {
        return PortError::Failed(format!("Ollama stream ended prematurely: {err}"));
    }
    PortError::Unavailable(format!("Ollama stream I/O error: {err}"))
}

fn read_error_snippet<R: Read>(reader: R) -> String {
    let mut bytes = Vec::new();
    let mut limited = reader.take(u64::try_from(MAX_ERROR_BODY_BYTES).unwrap_or(u64::MAX));
    drop(limited.read_to_end(&mut bytes));
    String::from_utf8_lossy(&bytes).trim().to_owned()
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, mpsc};
    use std::thread;

    use serde_json::Value;

    use super::*;
    use crate::ActiveTurnCancel;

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
            .expect("Content-Length header present");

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

    fn spawn_single_server<F>(handler: F) -> (String, thread::JoinHandle<()>)
    where
        F: FnOnce(TcpStream) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = listener.local_addr().expect("local addr");
        let handle = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept loopback connection");
            handler(stream);
        });
        (format!("http://{addr}"), handle)
    }

    /// Serves each connection on a loopback port with `route(request_line, body) -> (status, json)`.
    fn spawn_router_server<F>(route: F) -> String
    where
        F: Fn(&str, &str) -> (u16, String) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = listener.local_addr().expect("local addr");
        let _handle = thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut raw = Vec::new();
                let mut buf = [0_u8; 4096];
                let (header_end, content_length) = loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break (0, 0);
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&raw[..pos]).to_string();
                        let len = head
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        break (pos.saturating_add(4), len);
                    }
                };
                if header_end == 0 {
                    continue;
                }
                while raw.len() < header_end.saturating_add(content_length) {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
                let line = head.lines().next().unwrap_or("").to_owned();
                let body = String::from_utf8_lossy(&raw[header_end..]).to_string();
                let (status, json) = route(&line, &body);
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                );
                drop(stream.write_all(resp.as_bytes()));
            }
        });
        format!("http://{addr}")
    }

    fn fake_ollama(tags: &'static [&'static str], embed_only: &'static [&'static str]) -> String {
        spawn_router_server(move |line, body| {
            if line.starts_with("GET /api/tags") {
                let models: Vec<String> = tags
                    .iter()
                    .map(|name| format!(r#"{{"name":"{name}"}}"#))
                    .collect();
                return (200, format!(r#"{{"models":[{}]}}"#, models.join(",")));
            }
            if line.starts_with("POST /api/show") {
                let model = serde_json::from_str::<Value>(body)
                    .ok()
                    .and_then(|v| v["model"].as_str().map(str::to_owned))
                    .unwrap_or_default();
                if model.starts_with("broken") {
                    return (500, r#"{"error":"boom"}"#.to_owned());
                }
                if embed_only.contains(&model.as_str()) {
                    return (200, r#"{"capabilities":["embedding"]}"#.to_owned());
                }
                return (200, r#"{"capabilities":["completion","tools"]}"#.to_owned());
            }
            (404, "{}".to_owned())
        })
    }

    #[test]
    fn list_chat_models_keeps_completion_models_sorted_and_drops_embeddings() {
        let url = fake_ollama(
            &["zeta:1b", "nomic-embed-text", "alpha:7b"],
            &["nomic-embed-text"],
        );
        assert_eq!(
            list_chat_models(&url).expect("listing"),
            vec!["alpha:7b".to_owned(), "zeta:1b".to_owned()]
        );
    }

    #[test]
    fn list_chat_models_drops_cloud_names_from_the_local_list() {
        let url = fake_ollama(&["glm-5.4:cloud", "llama3:8b"], &[]);
        assert_eq!(
            list_chat_models(&url).expect("listing"),
            vec!["llama3:8b".to_owned()]
        );
    }

    #[test]
    fn list_chat_models_skips_models_whose_show_fails() {
        let url = fake_ollama(&["broken-model", "good:1b"], &[]);
        assert_eq!(
            list_chat_models(&url).expect("listing"),
            vec!["good:1b".to_owned()]
        );
    }

    #[test]
    fn list_chat_models_errors_when_nothing_listens() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);
        assert!(list_chat_models(&format!("http://{addr}")).is_err());
    }

    #[test]
    fn cloud_models_are_the_four_expected_names_in_order() {
        assert_eq!(
            OLLAMA_CLOUD_MODELS,
            [
                "glm-5.3-flash:cloud",
                "glm-5.4:cloud",
                "deepseek-v4.1-flash:1214-cloud",
                "deepseek-v4-pro:cloud"
            ]
        );
    }

    #[test]
    fn config_defaults_and_validation_rejects_invalid_inputs() {
        let default_cfg = OllamaConfig::default();
        assert_eq!(
            default_cfg.base_url, DEFAULT_OLLAMA_BASE_URL,
            "default base_url"
        );
        assert_eq!(default_cfg.model, DEFAULT_OLLAMA_MODEL, "default model");
        assert_eq!(
            default_cfg.keep_alive, DEFAULT_KEEP_ALIVE,
            "default keep_alive"
        );
        assert!(
            default_cfg.system_prompt.contains("markdown"),
            "default prompt instructs avoiding markdown"
        );
        assert!(
            default_cfg.validate().is_ok(),
            "default OllamaConfig validates"
        );

        let invalid_cases = [
            OllamaConfig {
                base_url: String::new(),
                ..OllamaConfig::default()
            },
            OllamaConfig {
                base_url: "https://127.0.0.1:11434".to_owned(),
                ..OllamaConfig::default()
            },
            OllamaConfig {
                base_url: "http://".to_owned(),
                ..OllamaConfig::default()
            },
            OllamaConfig {
                base_url: "http://127.0.0.1:11434/bad url".to_owned(),
                ..OllamaConfig::default()
            },
            OllamaConfig {
                model: "   ".to_owned(),
                ..OllamaConfig::default()
            },
            OllamaConfig {
                keep_alive: String::new(),
                ..OllamaConfig::default()
            },
            OllamaConfig {
                connect_timeout: Duration::ZERO,
                ..OllamaConfig::default()
            },
            OllamaConfig {
                read_timeout: Duration::ZERO,
                ..OllamaConfig::default()
            },
        ];

        for cfg in invalid_cases {
            assert!(
                matches!(cfg.validate(), Err(PortError::Failed(_))),
                "invalid config must return PortError::Failed: {cfg:?}"
            );
            assert!(
                matches!(OllamaLlmClient::new(cfg), Err(PortError::Failed(_))),
                "OllamaLlmClient::new must reject invalid config"
            );
        }
    }

    #[test]
    fn warm_up_sends_expected_payload_and_handles_success() {
        let (tx, rx) = mpsc::channel();
        let (base_url, server) = spawn_single_server(move |mut stream| {
            let req = read_http_request(&mut stream);
            tx.send(req).expect("send captured request");
            let body = br#"{"done":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(resp.as_bytes()).expect("write headers");
            stream.write_all(body).expect("write body");
        });

        let client = OllamaLlmClient::new(OllamaConfig {
            base_url: format!("{base_url}/"),
            ..OllamaConfig::default()
        })
        .expect("construct client");
        assert_eq!(client.config().model, DEFAULT_OLLAMA_MODEL, "config getter");

        client.warm_up().expect("warm_up succeeds");
        server.join().expect("server thread joins");

        let (request_line, json) = rx.recv().expect("captured warm_up request");
        assert!(
            request_line.starts_with("POST /api/chat "),
            "warm_up must target POST /api/chat: {request_line}"
        );
        assert_eq!(json["model"], DEFAULT_OLLAMA_MODEL, "model matches");
        assert_eq!(json["messages"], Value::Array(Vec::new()), "empty messages");
        assert_eq!(json["stream"], Value::Bool(false), "stream: false");
        assert_eq!(json["think"], Value::Bool(false), "think: false");
        assert_eq!(json["keep_alive"], DEFAULT_KEEP_ALIVE, "keep_alive matches");
    }

    #[test]
    fn stream_response_verifies_request_and_streams_ndjson_chunks() {
        let (tx, rx) = mpsc::channel();
        let (base_url, server) = spawn_single_server(move |mut stream| {
            let req = read_http_request(&mut stream);
            tx.send(req).expect("send captured request");

            let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            stream
                .write_all(headers.as_bytes())
                .expect("write chunked headers");

            let chunks = [
                "{\"message\":{\"content\":\"Hello\"},\"done\":false}\n",
                "\n",
                "{\"message\":{\"content\":\"\"},\"done\":false}\n",
                "{\"message\":{\"content\":\" world.\"},\"done\":false}\n",
                "{\"message\":{\"content\":\"\"},\"done\":true}\n",
            ];
            for line in chunks {
                let frame = format!("{:x}\r\n{line}\r\n", line.len());
                stream.write_all(frame.as_bytes()).expect("write chunk");
                stream.flush().expect("flush chunk");
            }
            stream
                .write_all(b"0\r\n\r\n")
                .expect("write terminal chunk");
        });

        let mut client = OllamaLlmClient::new(OllamaConfig {
            base_url,
            ..OllamaConfig::default()
        })
        .expect("construct client");

        let turn_id = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn_id);
        let history = vec![
            ChatMessage::user("Hi there"),
            ChatMessage::assistant("Hello!"),
            ChatMessage::user("How are you?"),
        ];

        let mut events = Vec::new();
        client
            .stream_response(turn_id, &history, &cancel, &mut |ev| events.push(ev))
            .expect("streaming turn succeeds");
        server.join().expect("server thread joins");

        assert_eq!(
            events,
            vec![
                ResponderEvent::TextDelta("Hello".to_owned()),
                ResponderEvent::TextDelta(" world.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "empty deltas must be skipped and TurnComplete emitted once"
        );

        let (request_line, json) = rx.recv().expect("captured chat request");
        assert!(
            request_line.starts_with("POST /api/chat "),
            "chat targets POST /api/chat: {request_line}"
        );
        assert_eq!(json["model"], DEFAULT_OLLAMA_MODEL, "model matches");
        assert_eq!(json["stream"], Value::Bool(true), "stream: true");
        assert_eq!(json["think"], Value::Bool(false), "think: false");
        assert_eq!(json["keep_alive"], DEFAULT_KEEP_ALIVE, "keep_alive matches");

        let sent_messages = json["messages"].as_array().expect("messages array");
        assert_eq!(
            sent_messages.len(),
            4,
            "system prompt plus 3 history messages"
        );
        assert_eq!(sent_messages[0]["role"], "system", "system role first");
        assert_eq!(
            sent_messages[0]["content"], DEFAULT_SYSTEM_PROMPT,
            "system prompt matches"
        );
        assert_eq!(sent_messages[1]["role"], "user", "first turn user");
        assert_eq!(sent_messages[1]["content"], "Hi there", "user content");
        assert_eq!(
            sent_messages[2]["role"], "assistant",
            "second turn assistant"
        );
        assert_eq!(sent_messages[2]["content"], "Hello!", "assistant content");
        assert_eq!(sent_messages[3]["role"], "user", "pending user");
        assert_eq!(
            sent_messages[3]["content"], "How are you?",
            "pending user content"
        );
    }

    #[test]
    fn pre_cancelled_turn_returns_cancelled_without_connecting() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = listener.local_addr().expect("local addr");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");

        let mut client = OllamaLlmClient::new(OllamaConfig {
            base_url: format!("http://{addr}"),
            ..OllamaConfig::default()
        })
        .expect("construct client");
        let cancel = ActiveTurnCancel::new();
        let mut events = Vec::new();
        let res = client.stream_response(
            TurnId::new(7),
            &[ChatMessage::user("hi")],
            &cancel,
            &mut |ev| events.push(ev),
        );
        assert_eq!(res, Err(PortError::Cancelled), "pre-cancelled turn aborts");
        assert!(events.is_empty(), "no events emitted");
        assert!(
            matches!(listener.accept(), Err(err) if err.kind() == io::ErrorKind::WouldBlock),
            "pre-cancelled turn must not open a TCP connection"
        );
    }

    #[test]
    fn mid_stream_active_turn_cancel_aborts_and_closes_socket() {
        let (closed_tx, closed_rx) = mpsc::channel();
        let (base_url, server) = spawn_single_server(move |mut stream| {
            drop(read_http_request(&mut stream));
            let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\n\r\n";
            stream
                .write_all(headers.as_bytes())
                .expect("write chunked headers");

            let first = "{\"message\":{\"content\":\"First chunk\"},\"done\":false}\n";
            let frame = format!("{:x}\r\n{first}\r\n", first.len());
            stream.write_all(frame.as_bytes()).expect("write first");
            stream.flush().expect("flush first");

            // Wait until the client drops the socket upon cancellation, causing writes or reads to detect EOF/reset.
            let mut probe = [0_u8; 1];
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .expect("set server read timeout");
            let read_res = stream.read(&mut probe);
            closed_tx
                .send(matches!(read_res, Ok(0) | Err(_)))
                .expect("report socket close");
        });

        let mut client = OllamaLlmClient::new(OllamaConfig {
            base_url,
            read_timeout: Duration::from_secs(2),
            ..OllamaConfig::default()
        })
        .expect("construct client");

        let turn_id = TurnId::new(11);
        let cancel = Arc::new(ActiveTurnCancel::with_active(turn_id));
        let cancel_on_delta = Arc::clone(&cancel);
        let mut events = Vec::new();

        let res = client.stream_response(
            turn_id,
            &[ChatMessage::user("Tell me a long story")],
            cancel.as_ref(),
            &mut |ev| {
                events.push(ev);
                assert!(
                    cancel_on_delta.cancel_turn(turn_id),
                    "first delta triggers barge-in cancellation"
                );
            },
        );

        assert_eq!(
            res,
            Err(PortError::Cancelled),
            "mid-stream cancellation returns PortError::Cancelled"
        );
        assert_eq!(
            events,
            vec![ResponderEvent::TextDelta("First chunk".to_owned())],
            "first chunk emitted before cancel check aborted stream"
        );
        assert!(
            closed_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("server observed socket status"),
            "dropping HTTP stream closed client socket promptly"
        );
        server.join().expect("server joins");
    }

    #[test]
    fn mid_stream_pause_wakes_on_cancel_poll_slice() {
        let (closed_tx, closed_rx) = mpsc::channel();
        let (base_url, server) = spawn_single_server(move |mut stream| {
            drop(read_http_request(&mut stream));
            let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\n\r\n";
            stream.write_all(headers.as_bytes()).expect("write headers");
            stream.flush().expect("flush headers");

            // Keep socket open without sending a second chunk; client must still abort via poll slice.
            let mut probe = [0_u8; 1];
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .expect("set read timeout");
            let read_res = stream.read(&mut probe);
            closed_tx
                .send(matches!(read_res, Ok(0) | Err(_)))
                .expect("report socket close");
        });

        let mut client = OllamaLlmClient::new(OllamaConfig {
            base_url,
            read_timeout: Duration::from_secs(5),
            ..OllamaConfig::default()
        })
        .expect("construct client");

        let turn_id = TurnId::new(15);
        let cancel = Arc::new(ActiveTurnCancel::with_active(turn_id));
        let cancel_bg = Arc::clone(&cancel);
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            assert!(
                cancel_bg.cancel_turn(turn_id),
                "background canceller must cancel active turn"
            );
        });

        let mut events = Vec::new();
        let res = client.stream_response(
            turn_id,
            &[ChatMessage::user("hello")],
            cancel.as_ref(),
            &mut |ev| events.push(ev),
        );
        canceller.join().expect("canceller joins");
        assert_eq!(
            res,
            Err(PortError::Cancelled),
            "paused stream wakes on poll slice and cancels"
        );
        assert!(events.is_empty(), "no events emitted on cancelled pause");
        assert!(
            closed_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("server observed closed socket"),
            "socket closed after cancellation"
        );
        server.join().expect("server joins");
    }

    #[test]
    fn transport_outage_maps_to_unavailable() {
        let probe_listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let closed_addr = probe_listener.local_addr().expect("local addr");
        drop(probe_listener);

        let mut down_client = OllamaLlmClient::new(OllamaConfig {
            base_url: format!("http://{closed_addr}"),
            connect_timeout: Duration::from_millis(250),
            read_timeout: Duration::from_millis(250),
            ..OllamaConfig::default()
        })
        .expect("construct client");
        let turn_id = TurnId::new(2);
        let cancel = ActiveTurnCancel::with_active(turn_id);
        let mut events = Vec::new();
        let down_err =
            down_client.stream_response(turn_id, &[ChatMessage::user("hi")], &cancel, &mut |ev| {
                events.push(ev);
            });
        assert!(
            matches!(down_err, Err(PortError::Unavailable(_))),
            "closed loopback port must map to PortError::Unavailable, got {down_err:?}"
        );
        assert!(
            matches!(down_client.warm_up(), Err(PortError::Unavailable(_))),
            "warm_up on closed port must map to PortError::Unavailable"
        );
    }

    #[test]
    fn http_and_json_errors_map_to_failed() {
        let turn_id = TurnId::new(2);
        let cancel = ActiveTurnCancel::with_active(turn_id);
        let mut events = Vec::new();

        // HTTP 404 -> PortError::Failed
        let (http_err_url, http_server) = spawn_single_server(|mut stream| {
            drop(read_http_request(&mut stream));
            let body = b"model not found";
            let resp = format!(
                "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(resp.as_bytes()).expect("write 404");
            stream.write_all(body).expect("write body");
        });
        let mut http_client = OllamaLlmClient::new(OllamaConfig {
            base_url: http_err_url,
            ..OllamaConfig::default()
        })
        .expect("client");
        let http_res =
            http_client.stream_response(turn_id, &[ChatMessage::user("hi")], &cancel, &mut |ev| {
                events.push(ev);
            });
        http_server.join().expect("server joins");
        assert!(
            matches!(http_res, Err(PortError::Failed(ref msg)) if msg.contains("404") && msg.contains("model not found")),
            "HTTP 404 must map to PortError::Failed with status and body, got {http_res:?}"
        );

        // Malformed JSON -> PortError::Failed
        let (bad_json_url, bad_json_server) = spawn_single_server(|mut stream| {
            drop(read_http_request(&mut stream));
            let body = b"{not-json}\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(resp.as_bytes()).expect("write headers");
            stream.write_all(body).expect("write bad json");
        });
        let mut bad_json_client = OllamaLlmClient::new(OllamaConfig {
            base_url: bad_json_url,
            ..OllamaConfig::default()
        })
        .expect("client");
        let bad_json_res = bad_json_client.stream_response(
            turn_id,
            &[ChatMessage::user("hi")],
            &cancel,
            &mut |ev| events.push(ev),
        );
        bad_json_server.join().expect("server joins");
        assert!(
            matches!(bad_json_res, Err(PortError::Failed(_))),
            "malformed NDJSON must map to PortError::Failed, got {bad_json_res:?}"
        );
    }

    #[test]
    fn ollama_error_payload_and_premature_eof_map_to_failed() {
        let turn_id = TurnId::new(2);
        let cancel = ActiveTurnCancel::with_active(turn_id);
        let mut events = Vec::new();

        // Ollama {"error": ...} payload -> PortError::Failed
        let (ollama_err_url, ollama_err_server) = spawn_single_server(|mut stream| {
            drop(read_http_request(&mut stream));
            let body = br#"{"error":"runner crashed"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(resp.as_bytes()).expect("write headers");
            stream.write_all(body).expect("write error payload");
        });
        let mut ollama_err_client = OllamaLlmClient::new(OllamaConfig {
            base_url: ollama_err_url,
            ..OllamaConfig::default()
        })
        .expect("client");
        let ollama_err_res = ollama_err_client.stream_response(
            turn_id,
            &[ChatMessage::user("hi")],
            &cancel,
            &mut |ev| events.push(ev),
        );
        ollama_err_server.join().expect("server joins");
        assert!(
            matches!(ollama_err_res, Err(PortError::Failed(ref msg)) if msg.contains("runner crashed")),
            "Ollama error JSON must map to PortError::Failed, got {ollama_err_res:?}"
        );

        // Premature EOF before done: true -> PortError::Failed
        let (eof_url, eof_server) = spawn_single_server(|mut stream| {
            drop(read_http_request(&mut stream));
            let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n";
            let chunk = "{\"message\":{\"content\":\"partial\"},\"done\":false}\n";
            stream.write_all(headers.as_bytes()).expect("write headers");
            stream.write_all(chunk.as_bytes()).expect("write partial");
        });
        let mut eof_client = OllamaLlmClient::new(OllamaConfig {
            base_url: eof_url,
            ..OllamaConfig::default()
        })
        .expect("client");
        let mut eof_events = Vec::new();
        let eof_res =
            eof_client.stream_response(turn_id, &[ChatMessage::user("hi")], &cancel, &mut |ev| {
                eof_events.push(ev);
            });
        eof_server.join().expect("server joins");
        assert!(
            matches!(eof_res, Err(PortError::Failed(_))),
            "premature EOF before done: true must map to PortError::Failed, got {eof_res:?}"
        );
        assert_eq!(
            eof_events,
            vec![ResponderEvent::TextDelta("partial".to_owned())],
            "partial chunk was delivered before premature EOF failed"
        );
    }

    #[test]
    fn delayed_headers_over_100ms_still_stream_normally() {
        let (base_url, server) = spawn_single_server(|mut stream| {
            drop(read_http_request(&mut stream));
            // Simulate prompt eval / TTFT latency (> 100 ms) before Ollama sends HTTP headers.
            thread::sleep(Duration::from_millis(250));
            let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            stream.write_all(headers.as_bytes()).expect("write headers");
            let chunks = [
                "{\"message\":{\"content\":\"Ready\"},\"done\":false}\n",
                "{\"message\":{\"content\":\" now.\"},\"done\":true}\n",
            ];
            for line in chunks {
                let frame = format!("{:x}\r\n{line}\r\n", line.len());
                stream.write_all(frame.as_bytes()).expect("write chunk");
                stream.flush().expect("flush chunk");
            }
            stream
                .write_all(b"0\r\n\r\n")
                .expect("write terminal chunk");
        });

        let mut client = OllamaLlmClient::new(OllamaConfig {
            base_url,
            read_timeout: Duration::from_secs(2),
            ..OllamaConfig::default()
        })
        .expect("construct client");

        let turn_id = TurnId::new(21);
        let cancel = ActiveTurnCancel::with_active(turn_id);
        let mut events = Vec::new();
        client
            .stream_response(turn_id, &[ChatMessage::user("hello")], &cancel, &mut |ev| {
                events.push(ev);
            })
            .expect("delayed headers within read_timeout must stream cleanly");
        server.join().expect("server joins");

        assert_eq!(
            events,
            vec![
                ResponderEvent::TextDelta("Ready".to_owned()),
                ResponderEvent::TextDelta(" now.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "all chunks delivered after delayed headers"
        );
    }

    #[test]
    fn cancel_during_header_wait_aborts_and_keeps_client_reusable() {
        use std::time::Instant;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = listener.local_addr().expect("local addr");
        let (closed_tx, closed_rx) = mpsc::channel();

        let server = thread::spawn(move || {
            // Connection 1: hold without sending headers until client closes socket.
            let (mut stream1, _) = listener.accept().expect("accept turn 1");
            drop(read_http_request(&mut stream1));
            let mut probe = [0_u8; 1];
            stream1
                .set_read_timeout(Some(Duration::from_secs(3)))
                .expect("set read timeout");
            let read_res = stream1.read(&mut probe);
            closed_tx
                .send(matches!(read_res, Ok(0) | Err(_)))
                .expect("report socket close");

            // Connection 2: verify a fresh turn on the same client succeeds normally.
            let (mut stream2, _) = listener.accept().expect("accept turn 2");
            drop(read_http_request(&mut stream2));
            let body = "{\"message\":{\"content\":\"Recovered.\"},\"done\":true}\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream2
                .write_all(resp.as_bytes())
                .expect("write turn 2 headers");
            stream2
                .write_all(body.as_bytes())
                .expect("write turn 2 body");
        });

        let mut client = OllamaLlmClient::new(OllamaConfig {
            base_url: format!("http://{addr}"),
            read_timeout: Duration::from_secs(5),
            ..OllamaConfig::default()
        })
        .expect("construct client");

        let turn1 = TurnId::new(31);
        let cancel = Arc::new(ActiveTurnCancel::with_active(turn1));
        let cancel_bg = Arc::clone(&cancel);
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            assert!(
                cancel_bg.cancel_turn(turn1),
                "background thread cancels turn 1 during header wait"
            );
        });

        let started = Instant::now();
        let mut turn1_events = Vec::new();
        let res1 = client.stream_response(
            turn1,
            &[ChatMessage::user("stalled prompt")],
            cancel.as_ref(),
            &mut |ev| turn1_events.push(ev),
        );
        let elapsed = started.elapsed();
        canceller.join().expect("canceller joins");

        assert_eq!(
            res1,
            Err(PortError::Cancelled),
            "cancellation during header wait returns PortError::Cancelled"
        );
        assert!(
            turn1_events.is_empty(),
            "no events emitted on cancelled turn 1"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "header-wait cancellation must abort promptly (took {elapsed:?})"
        );
        assert!(
            closed_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("server observed turn 1 socket close"),
            "agent.shutdown() closed the stalled header-wait socket"
        );

        let turn2 = TurnId::new(32);
        cancel.set_active(turn2);
        let mut turn2_events = Vec::new();
        client
            .stream_response(
                turn2,
                &[ChatMessage::user("next turn")],
                cancel.as_ref(),
                &mut |ev| turn2_events.push(ev),
            )
            .expect("client remains reusable after cancelling previous turn");
        server.join().expect("server joins");

        assert_eq!(
            turn2_events,
            vec![
                ResponderEvent::TextDelta("Recovered.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "second turn streamed cleanly on same OllamaLlmClient"
        );
    }

    #[test]
    fn effective_system_prompt_handles_empty_normalized_and_capped_vocabulary() {
        let empty_cfg = OllamaConfig {
            system_prompt: "  Keep exact spacing.  ".to_owned(),
            vocabulary: Vec::new(),
            ..OllamaConfig::default()
        };
        assert_eq!(
            empty_cfg.effective_system_prompt(),
            "  Keep exact spacing.  ",
            "empty vocabulary leaves system_prompt byte-identical"
        );

        let blank_only_cfg = OllamaConfig {
            system_prompt: "  Keep exact spacing.  ".to_owned(),
            vocabulary: vec!["   ".to_owned(), "\t\n".to_owned()],
            ..OllamaConfig::default()
        };
        assert_eq!(
            blank_only_cfg.effective_system_prompt(),
            "  Keep exact spacing.  ",
            "blank-only vocabulary leaves system_prompt byte-identical"
        );

        let populated_cfg = OllamaConfig {
            system_prompt: "Base prompt.".to_owned(),
            vocabulary: vec![
                "  Vort\0ac  ".to_owned(),
                "vortac".to_owned(),
                "Kokoro".to_owned(),
            ],
            ..OllamaConfig::default()
        };
        assert_eq!(
            populated_cfg.effective_system_prompt(),
            "Base prompt.\nKnown domain terms: Vortac, Kokoro",
            "populated vocabulary appends deduplicated Known domain terms line"
        );

        let empty_prompt_cfg = OllamaConfig {
            system_prompt: "   ".to_owned(),
            vocabulary: vec!["Vortac".to_owned()],
            ..OllamaConfig::default()
        };
        assert_eq!(
            empty_prompt_cfg.effective_system_prompt(),
            "Known domain terms: Vortac",
            "blank system_prompt emits Known domain terms line directly"
        );

        // Term cap: > 64 short terms stops at MAX_LLM_VOCAB_TERMS.
        let many_short: Vec<String> = (0..100).map(|idx| format!("T{idx}")).collect();
        let term_capped_cfg = OllamaConfig {
            system_prompt: "Base.".to_owned(),
            vocabulary: many_short,
            ..OllamaConfig::default()
        };
        let term_capped_prompt = term_capped_cfg.effective_system_prompt();
        let hint_line = term_capped_prompt
            .strip_prefix("Base.\nKnown domain terms: ")
            .expect("term-capped prompt includes prefix");
        let included_terms: Vec<&str> = hint_line.split(", ").collect();
        assert_eq!(
            included_terms.len(),
            MAX_LLM_VOCAB_TERMS,
            "term count is capped at MAX_LLM_VOCAB_TERMS"
        );
        assert_eq!(
            included_terms.last().copied(),
            Some("T63"),
            "term cap includes first 64 terms in order"
        );

        // Char cap: many long terms cap total hint line at <= MAX_LLM_VOCAB_HINT_CHARS without splitting.
        let many_long: Vec<String> = (0..30)
            .map(|idx| format!("DomainTermNumber{idx:02}ExtraLengthSuffix"))
            .collect();
        let char_capped_cfg = OllamaConfig {
            system_prompt: "Base.".to_owned(),
            vocabulary: many_long,
            ..OllamaConfig::default()
        };
        let char_capped_prompt = char_capped_cfg.effective_system_prompt();
        let char_hint_line = char_capped_prompt
            .strip_prefix("Base.\n")
            .expect("char-capped prompt includes newline");
        assert!(
            char_hint_line.chars().count() <= MAX_LLM_VOCAB_HINT_CHARS,
            "hint line stays within MAX_LLM_VOCAB_HINT_CHARS ({})",
            char_hint_line.chars().count()
        );
        assert!(
            char_hint_line
                .strip_prefix("Known domain terms: ")
                .expect("prefix present")
                .split(", ")
                .all(|term| term.ends_with("ExtraLengthSuffix")),
            "no term is split mid-word when char budget is reached"
        );

        // Single oversized term (> MAX_LLM_VOCAB_HINT_CHARS) leaves system_prompt unchanged.
        let oversized_cfg = OllamaConfig {
            system_prompt: "Base.".to_owned(),
            vocabulary: vec!["X".repeat(MAX_LLM_VOCAB_HINT_CHARS)],
            ..OllamaConfig::default()
        };
        assert_eq!(
            oversized_cfg.effective_system_prompt(),
            "Base.",
            "oversized single term leaves system_prompt unchanged without dangling prefix"
        );
    }

    #[test]
    fn stream_response_sends_effective_system_prompt_with_vocabulary() {
        let (tx, rx) = mpsc::channel();
        let (base_url, server) = spawn_single_server(move |mut stream| {
            let req = read_http_request(&mut stream);
            tx.send(req).expect("send captured request");
            let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            stream.write_all(headers.as_bytes()).expect("write headers");
            let line = "{\"message\":{\"content\":\"Okay.\"},\"done\":true}\n";
            let frame = format!("{:x}\r\n{line}\r\n", line.len());
            stream.write_all(frame.as_bytes()).expect("write chunk");
            stream.write_all(b"0\r\n\r\n").expect("write terminal");
        });

        let cfg = OllamaConfig {
            base_url,
            vocabulary: vec!["Vortac".to_owned(), "Parakeet".to_owned()],
            ..OllamaConfig::default()
        };
        let expected_prompt = cfg.effective_system_prompt();
        let mut client = OllamaLlmClient::new(cfg).expect("construct client");

        let turn_id = TurnId::new(41);
        let cancel = ActiveTurnCancel::with_active(turn_id);
        let mut events = Vec::new();
        client
            .stream_response(
                turn_id,
                &[ChatMessage::user("Explain Vortac.")],
                &cancel,
                &mut |ev| events.push(ev),
            )
            .expect("stream_response succeeds");
        server.join().expect("server joins");

        let (_, json) = rx.recv().expect("captured chat request");
        let sent_messages = json["messages"].as_array().expect("messages array");
        assert_eq!(sent_messages[0]["role"], "system", "system message first");
        assert_eq!(
            sent_messages[0]["content"], expected_prompt,
            "POST /api/chat carries effective_system_prompt"
        );
    }
}
